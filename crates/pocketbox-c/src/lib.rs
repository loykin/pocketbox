//! [`pocketbox::Machine`] for C. `include/pocketbox.h` says what the functions do and what callers
//! have to keep to; it and this file have to agree.
//!
//! Text for the reason of a failure goes to a pointer of the caller rather than to a variable of
//! the thread, as Go moves its functions between threads.

// What callers have to keep to is in the header, once for all functions.
#![allow(clippy::missing_safety_doc)]

use pocketbox::boxes::{self, Open, State};
use pocketbox::machine::Start;
use pocketbox::{Error, Machine, Output, Process, Result, VERSION as VERSION_TEXT};
use std::ffi::{CStr, CString, c_char, c_void};
use std::mem::take;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null_mut;
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

/// How a machine is to start, or what is wrong with that.
pub struct Options(std::result::Result<Start, String>);

/// As [`Options`], of a command.
pub struct Command(std::result::Result<Parts, String>);

#[derive(Default)]
struct Parts {
    program: Vec<String>,
    user: Option<String>,
    folder: Option<String>,
    env: Vec<(String, String)>,
    input: Option<Vec<u8>>,
    open: bool,
    timeout: Option<Duration>,
}

#[repr(C)]
pub struct COutput {
    code: i32,
    out: *mut c_char,
    out_size: usize,
    err: *mut c_char,
    err_size: usize,
}

/// A copy of the text at `text`.
///
/// # Safety
/// It is NULL or ends with a zero byte.
unsafe fn text(text: *const c_char, what: &str) -> std::result::Result<String, String> {
    if text.is_null() {
        return Err(format!("{what} is NULL"));
    }
    let text = unsafe { CStr::from_ptr(text) };
    let text = text
        .to_str()
        .map_err(|_| format!("{what} is not UTF-8: {text:?}"))?;
    Ok(text.into())
}

/// As [`text`], with an error of the library.
///
/// # Safety
/// As for [`text`].
unsafe fn given(pointer: *const c_char, what: &str) -> Result<String> {
    unsafe { text(pointer, what) }.map_err(Error::other)
}

/// The object at `pointer`.
///
/// # Safety
/// It is NULL or came from here and was not freed.
unsafe fn known<'a, T>(pointer: *const T, what: &str) -> Result<&'a T> {
    unsafe { pointer.as_ref() }.ok_or_else(|| Error::other(format!("the {what} is NULL")))
}

/// The result of `work`, or `failed` and the reason in `error`. No panic gets to the caller.
///
/// # Safety
/// `error` is NULL or can be written to.
unsafe fn told<T>(error: *mut *mut c_char, failed: T, work: impl FnOnce() -> Result<T>) -> T {
    let why = match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(value)) => return value,
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "pocketbox failed, which is a mistake in it".into(),
    };
    if !error.is_null() {
        unsafe { *error = c_text(why.into_bytes()).0 };
    }
    failed
}

/// The bytes with a zero byte after them, and their count. [`free_text`] frees them.
fn c_text(mut bytes: Vec<u8>) -> (*mut c_char, usize) {
    let size = bytes.len();
    bytes.push(0);
    // The count is not known when they are freed: it is kept before them.
    let mut all = Vec::with_capacity(HEAD + bytes.len());
    all.extend((bytes.len() as u64).to_ne_bytes());
    all.resize(HEAD, 0);
    all.append(&mut bytes);
    let start = Box::into_raw(all.into_boxed_slice()).cast::<u8>();
    (unsafe { start.add(HEAD) }.cast(), size)
}

const HEAD: usize = 16;

/// # Safety
/// `text` is NULL or from [`c_text`].
unsafe fn free_text(text: *mut c_char) {
    if text.is_null() {
        return;
    }
    unsafe {
        let start = text.cast::<u8>().sub(HEAD);
        let count = u64::from_ne_bytes(start.cast::<[u8; 8]>().read());
        let all = std::ptr::slice_from_raw_parts_mut(start, HEAD + count as usize);
        drop(Box::from_raw(all));
    }
}

/// # Safety
/// `pointer` is NULL or a `Box` that nobody uses any more.
unsafe fn free<T>(pointer: *mut T) {
    if !pointer.is_null() {
        // What it does while it is dropped is not for the caller either.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(pointer) })));
    }
}

fn boxed<T>(value: T) -> *mut T {
    Box::into_raw(Box::new(value))
}

fn output(output: Output) -> *mut COutput {
    let (out, out_size) = c_text(output.stdout);
    let (err, err_size) = c_text(output.stderr);
    boxed(COutput {
        code: output.code,
        out,
        out_size,
        err,
        err_size,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pocketbox_version() -> *const c_char {
    static VERSION: LazyLock<CString> = LazyLock::new(|| CString::new(VERSION_TEXT).unwrap());
    VERSION.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn pocketbox_abi_version() -> u32 {
    env!("POCKETBOX_ABI_VERSION").parse().unwrap()
}

#[unsafe(no_mangle)]
pub extern "C" fn pocketbox_core_id() -> *const c_char {
    static ID: LazyLock<CString> = LazyLock::new(|| CString::new(pocketbox::CORE_ID).unwrap());
    ID.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn pocketbox_guest() -> *const c_char {
    static GUEST: LazyLock<CString> =
        LazyLock::new(|| CString::new(pocketbox::GUEST.release).unwrap());
    GUEST.as_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_string_free(text: *mut c_char) {
    unsafe { free_text(text) }
}

#[unsafe(no_mangle)]
pub extern "C" fn pocketbox_carries_linux() -> bool {
    pocketbox::guest_files().is_some()
}

type Tell = unsafe extern "C" fn(*const c_char, *mut c_void);

/// Whom to tell, and what they want back.
struct Told(Option<Tell>, *mut c_void);

// The caller said that any thread may have it.
unsafe impl Send for Told {}
unsafe impl Sync for Told {}

/// Held while somebody is told, so that whoever changes it knows that the one before is not in use.
static TOLD: RwLock<Told> = RwLock::new(Told(None, null_mut()));

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_on_kernel_compile(tell: Option<Tell>, data: *mut c_void) {
    *TOLD.write().unwrap() = Told(tell, data);
    pocketbox::on_kernel_compile(|why| {
        let told = TOLD.read().unwrap();
        if let Told(Some(tell), data) = *told {
            let (why, _) = c_text(why.into());
            unsafe {
                tell(why, data);
                free_text(why);
            }
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_open(file: *const c_char) -> *mut Options {
    boxed(Options(
        unsafe { text(file, "the file of the box") }.map(Machine::open),
    ))
}

#[unsafe(no_mangle)]
pub extern "C" fn pocketbox_plain() -> *mut Options {
    boxed(Options(Ok(Machine::plain())))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_options_free(options: *mut Options) {
    unsafe { free(options) }
}

/// Changes options that have no mistake yet.
///
/// # Safety
/// As for [`known`].
unsafe fn change(
    options: *mut Options,
    how: impl FnOnce(Start) -> std::result::Result<Start, String>,
) {
    if let Some(Options(options)) = unsafe { options.as_mut() }
        && let Ok(start) = options
    {
        *options = how(take(start));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_set_temporary(options: *mut Options) {
    unsafe { change(options, |o| Ok(o.temporary())) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_set_trust(options: *mut Options) {
    unsafe { change(options, |o| Ok(o.trust())) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_set_resume(options: *mut Options) {
    unsafe { change(options, |o| Ok(o.resume())) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_set_anew(options: *mut Options) {
    unsafe { change(options, |o| Ok(o.anew())) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_set_memory(options: *mut Options, mib: u32) {
    unsafe { change(options, |o| Ok(o.memory(mib))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_set_cpus(options: *mut Options, count: u32) {
    unsafe { change(options, |o| Ok(o.cpus(count))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_allow_host(options: *mut Options, host: *const c_char) {
    unsafe { change(options, |o| Ok(o.allow_host(text(host, "a host")?))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_allow_internet(options: *mut Options) {
    unsafe { change(options, |o| Ok(o.allow_internet())) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_publish(options: *mut Options, port: u16) {
    unsafe { change(options, |o| Ok(o.publish(port))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_publish_at(options: *mut Options, from: u16, port: u16) {
    unsafe { change(options, |o| Ok(o.publish_at(from, port))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_share(
    options: *mut Options,
    folder: *const c_char,
    at: *const c_char,
    read_only: bool,
) {
    unsafe {
        change(options, |o| {
            let folder = text(folder, "a shared folder")?;
            let at = text(at, "the place of a shared folder")?;
            Ok(if read_only {
                o.share_read_only(folder, at)
            } else {
                o.share(folder, at)
            })
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_start(
    options: *const Options,
    error: *mut *mut c_char,
) -> *mut Machine {
    unsafe { told(error, null_mut(), || start(options)?.start().map(boxed)) }
}

/// The options for the Rust library, which is to start or make something.
///
/// # Safety
/// As for [`known`].
unsafe fn start(options: *const Options) -> Result<Start> {
    // Nobody else has the wasmtime in here.
    pocketbox::use_signals();
    let options = unsafe { known(options, "options") }?;
    options.0.clone().map_err(Error::other)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_create(
    options: *const Options,
    size: u64,
    error: *mut *mut c_char,
) -> bool {
    let size = if size == 0 { 32 << 30 } else { size };
    unsafe {
        told(error, false, || {
            let _ = start(options)?.create(size)?;
            Ok(true)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_snapshot(
    machine: *const Machine,
    name: *const c_char,
    error: *mut *mut c_char,
) -> bool {
    unsafe {
        told(error, false, || {
            let name = given(name, NAME)?;
            known(machine, "machine")?.snapshot(&name)?;
            Ok(true)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_backup(
    machine: *const Machine,
    place: *const c_char,
    keep: u32,
    error: *mut *mut c_char,
) -> *mut c_char {
    unsafe {
        told(error, null_mut(), || {
            let (machine, place) = (known(machine, "machine")?, given(place, PLACE)?);
            let made = machine.backup(&place, last(keep), &|_, _| {})?;
            Ok(c_text(made.to.into_bytes()).0)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_pause(machine: *const Machine, error: *mut *mut c_char) -> bool {
    unsafe {
        told(error, false, || {
            known(machine, "machine")?.pause()?;
            Ok(true)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_resumed(machine: *const Machine) -> *mut Process {
    unsafe {
        told(null_mut(), null_mut(), || {
            let next = known(machine, "machine")?.next_resumed();
            Ok(next.map_or(null_mut(), boxed))
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_port(
    machine: *const Machine,
    port: u16,
    error: *mut *mut c_char,
) -> i32 {
    unsafe {
        told(error, -1, || {
            Ok(known(machine, "machine")?.port(port)?.into())
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_wait_for_port(
    machine: *const Machine,
    port: u16,
    timeout_ms: u64,
    error: *mut *mut c_char,
) -> bool {
    unsafe {
        told(error, false, || {
            let timeout = Duration::from_millis(timeout_ms);
            known(machine, "machine")?.wait_for_port(port, timeout)?;
            Ok(true)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_stop(machine: *const Machine, error: *mut *mut c_char) -> bool {
    unsafe {
        told(error, false, || {
            known(machine, "machine")?.stop()?;
            Ok(true)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_machine_free(machine: *mut Machine) {
    unsafe { free(machine) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_command_new(parts: *const *const c_char) -> *mut Command {
    let mut program = Vec::new();
    let read = || {
        if parts.is_null() {
            return Err("the command is NULL".into());
        }
        loop {
            let part = unsafe { *parts.add(program.len()) };
            if part.is_null() {
                break;
            }
            program.push(unsafe { text(part, "a part of the command") }?);
        }
        Ok(Parts {
            program,
            ..Parts::default()
        })
    };
    boxed(Command(read()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_command_free(command: *mut Command) {
    unsafe { free(command) }
}

/// As [`change`], for a command.
///
/// # Safety
/// As for [`known`].
unsafe fn add(
    command: *mut Command,
    how: impl FnOnce(&mut Parts) -> std::result::Result<(), String>,
) {
    if let Some(Command(command)) = unsafe { command.as_mut() }
        && let Ok(parts) = command
        && let Err(e) = how(parts)
    {
        *command = Err(e);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_command_user(command: *mut Command, name: *const c_char) {
    unsafe {
        add(command, |c| {
            c.user = Some(text(name, "the user of the command")?);
            Ok(())
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_command_folder(command: *mut Command, path: *const c_char) {
    unsafe {
        add(command, |c| {
            c.folder = Some(text(path, "the folder of the command")?);
            Ok(())
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_command_env(
    command: *mut Command,
    name: *const c_char,
    value: *const c_char,
) {
    unsafe {
        add(command, |c| {
            let name = text(name, "the name of a variable")?;
            let value = text(value, "the value of a variable")?;
            c.env.push((name, value));
            Ok(())
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_command_input(
    command: *mut Command,
    bytes: *const c_void,
    size: usize,
) {
    unsafe {
        add(command, |c| {
            c.input = Some(match (bytes.is_null(), size) {
                (_, 0) => Vec::new(),
                (true, _) => return Err("the input of the command is NULL".into()),
                _ => std::slice::from_raw_parts(bytes.cast::<u8>(), size).to_vec(),
            });
            Ok(())
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_command_open_input(command: *mut Command) {
    unsafe {
        add(command, |c| {
            c.open = true;
            Ok(())
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_command_timeout(command: *mut Command, timeout_ms: u64) {
    unsafe {
        add(command, |c| {
            c.timeout = Some(Duration::from_millis(timeout_ms));
            Ok(())
        })
    }
}

/// The same command for the Rust library.
///
/// # Safety
/// As for [`known`].
unsafe fn command<'a>(
    machine: *const Machine,
    command: *const Command,
) -> Result<pocketbox::machine::Command<'a>> {
    let machine = unsafe { known(machine, "machine") }?;
    let parts = unsafe { known(command, "command") }?.0.as_ref();
    let parts = parts.map_err(|e| Error::other(e.clone()))?;
    let mut command = machine.command(parts.program.clone());
    if let Some(user) = &parts.user {
        command = command.user(user);
    }
    if let Some(folder) = &parts.folder {
        command = command.folder(folder);
    }
    for (name, value) in &parts.env {
        command = command.env(name, value);
    }
    if let Some(input) = &parts.input {
        command = command.input(input.clone());
    }
    if parts.open {
        command = command.open_input();
    }
    if let Some(timeout) = parts.timeout {
        command = command.timeout(timeout);
    }
    Ok(command)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_run(
    machine: *const Machine,
    what: *const Command,
    error: *mut *mut c_char,
) -> *mut COutput {
    unsafe {
        told(error, null_mut(), || {
            command(machine, what)?.output().map(output)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_output_free(output: *mut COutput) {
    unsafe {
        if let Some(output) = output.as_ref() {
            free_text(output.out);
            free_text(output.err);
        }
        free(output);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_spawn(
    machine: *const Machine,
    what: *const Command,
    error: *mut *mut c_char,
) -> *mut Process {
    unsafe {
        told(error, null_mut(), || {
            command(machine, what)?.spawn().map(boxed)
        })
    }
}

/// # Safety
/// `process` as for [`known`], and `size` bytes can be written to `to`.
unsafe fn read(
    process: *const Process,
    to: *mut c_void,
    size: usize,
    how: fn(&Process, &mut [u8]) -> usize,
) -> usize {
    if to.is_null() || size == 0 {
        return 0;
    }
    unsafe {
        told(null_mut(), 0, || {
            // It may not be initialized for its caller.
            to.cast::<u8>().write_bytes(0, size);
            let to = std::slice::from_raw_parts_mut(to.cast::<u8>(), size);
            Ok(how(known(process, "process")?, to))
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_process_command(process: *const Process) -> *mut c_char {
    unsafe {
        told(null_mut(), null_mut(), || {
            Ok(json(known(process, "process")?.command().into()))
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_process_read(
    process: *const Process,
    to: *mut c_void,
    size: usize,
) -> usize {
    unsafe { read(process, to, size, Process::read) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_process_read_errors(
    process: *const Process,
    to: *mut c_void,
    size: usize,
) -> usize {
    unsafe { read(process, to, size, Process::read_errors) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_process_write(
    process: *const Process,
    bytes: *const c_void,
    size: usize,
    error: *mut *mut c_char,
) -> bool {
    unsafe {
        told(error, false, || {
            let process = known(process, "process")?;
            if size > 0 {
                let bytes = known(bytes.cast::<u8>(), "input")?;
                process.write(std::slice::from_raw_parts(bytes, size))?;
            }
            Ok(true)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_process_close_input(process: *const Process) {
    if let Some(process) = unsafe { process.as_ref() } {
        process.close_input();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_process_stop(process: *const Process, grace_ms: u64) {
    if let Some(process) = unsafe { process.as_ref() } {
        process.stop(Duration::from_millis(grace_ms));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_process_kill(process: *const Process) {
    if let Some(process) = unsafe { process.as_ref() } {
        process.kill();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_process_wait(
    process: *const Process,
    error: *mut *mut c_char,
) -> *mut COutput {
    unsafe {
        told(error, null_mut(), || {
            known(process, "process")?.wait().map(output)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_process_free(process: *mut Process) {
    unsafe { free(process) }
}

const PLACE: &str = "the place of the backups";
const FILE: &str = "the file of the box";
const NAME: &str = "the name of the snapshot";

/// How many backups to keep. None is all.
fn last(keep: u32) -> Option<usize> {
    (keep != 0).then_some(keep as usize)
}

fn json(value: serde_json::Value) -> *mut c_char {
    c_text(value.to_string().into_bytes()).0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_box_state(
    file: *const c_char,
    error: *mut *mut c_char,
) -> *mut c_char {
    unsafe {
        told(error, null_mut(), || {
            Ok(json(match boxes::state(given(file, FILE)?.as_ref())? {
                State::Running(info) => serde_json::json!({
                    "state": "running",
                    "since": boxes::iso(info.since()),
                    "pid": info.pid,
                    "command": info.command,
                    "work": info.work.map(|work| work.display().to_string()),
                    "allow-hosts": info.allow_hosts,
                    "publish": info.publish,
                }),
                State::Paused(info) => serde_json::json!({
                    "state": "paused",
                    "since": boxes::iso(info.since()),
                    "command": info.command,
                }),
                State::Stopped => serde_json::json!({ "state": "stopped" }),
                _ => serde_json::json!({ "state": "busy" }),
            }))
        })
    }
}

/// Does `work` with a box that does not run, and what it is called with.
///
/// # Safety
/// As for [`text`] and [`told`].
unsafe fn with_box(
    file: *const c_char,
    name: *const c_char,
    error: *mut *mut c_char,
    work: fn(&Open, &str) -> Result<()>,
) -> bool {
    unsafe {
        told(error, false, || {
            let (file, name) = (given(file, FILE)?, given(name, NAME)?);
            let open = Open::new(file.as_ref())?;
            work(&open, &name)?;
            open.close()?;
            Ok(true)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_box_snapshot(
    file: *const c_char,
    name: *const c_char,
    error: *mut *mut c_char,
) -> bool {
    unsafe { with_box(file, name, error, Open::snapshot) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_box_delete_snapshot(
    file: *const c_char,
    name: *const c_char,
    error: *mut *mut c_char,
) -> bool {
    unsafe { with_box(file, name, error, Open::delete_snapshot) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_box_restore(
    file: *const c_char,
    name: *const c_char,
    error: *mut *mut c_char,
) -> bool {
    unsafe { with_box(file, name, error, Open::restore) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_box_snapshots(
    file: *const c_char,
    error: *mut *mut c_char,
) -> *mut c_char {
    unsafe {
        told(error, null_mut(), || {
            let open = Open::new(given(file, FILE)?.as_ref())?;
            let list = open.snapshots().into_iter();
            let list =
                list.map(|s| serde_json::json!({ "name": s.name, "made": boxes::iso(s.made) }));
            let list = list.collect();
            open.close()?;
            Ok(json(list))
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_box_backup(
    file: *const c_char,
    place: *const c_char,
    keep: u32,
    error: *mut *mut c_char,
) -> *mut c_char {
    unsafe {
        told(error, null_mut(), || {
            let (file, place) = (given(file, FILE)?, given(place, PLACE)?);
            let made = boxes::backup(file.as_ref(), &place, last(keep), &|_, _| {})?;
            Ok(c_text(made.to.into_bytes()).0)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_backups(
    place: *const c_char,
    error: *mut *mut c_char,
) -> *mut c_char {
    unsafe {
        told(error, null_mut(), || {
            let place = given(place, PLACE)?;
            let place = place.trim_end_matches('/');
            let list = boxes::backups(place)?.into_iter().map(|b| {
                let name = format!("{place}/{}", b.name);
                serde_json::json!({ "backup": name, "size": b.size, "made": b.made() })
            });
            Ok(json(list.collect()))
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pocketbox_fetch(
    from: *const c_char,
    to: *const c_char,
    error: *mut *mut c_char,
) -> *mut c_char {
    unsafe {
        told(error, null_mut(), || {
            let from = given(from, "the backup")?;
            let to = match to.is_null() {
                true => None,
                false => Some(given(to, FILE)?.into()),
            };
            let there = boxes::fetch(&from, to, &|_, _| {})?;
            Ok(c_text(there.display().to_string().into_bytes()).0)
        })
    }
}
