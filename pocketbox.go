// Package pocketbox runs a Linux inside a Go program: commands in it, and servers to connect to.
//
// The Linux and all it needs is in the program that is built. It needs no C compiler for that, and
// nothing to be installed or downloaded where the program runs. At its first start the library is
// unpacked into the cache of the user, or for this start only if it cannot be kept there.
package pocketbox

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"runtime"
	"sync"
	"time"
	"unsafe"
)

// CoreID identifies the build of the library inside this program. Like the three below it is empty
// where the library cannot be loaded; Start says why.
func CoreID() string { return about(func() *byte { return lib.CoreId() }) }

// Guest is the release of the Linux inside, at https://github.com/loykin/pocketbox/releases/tag/ and
// this. That has its source and licences.
func Guest() string { return about(func() *byte { return lib.Guest() }) }

// Version returns the version of the Rust library.
func Version() string { return about(func() *byte { return lib.Version() }) }

// ABIVersion returns the revision of the C interface of the library.
func ABIVersion() uint32 {
	if load() != nil {
		return 0
	}
	return lib.AbiVersion()
}

func about(tell func() *byte) string {
	if load() != nil {
		return ""
	}
	return text(tell())
}

// Options say how a machine is to start.
type Options struct {
	// File is a box that Create or `pocketbox new` made. Without it there is nothing but the Linux of
	// pocketbox, with its files in memory.
	File string
	// Temporary forgets at the end what was changed in the box, which many can use at once then.
	Temporary bool
	// Trust lets the box have the hosts and ports it asks for in its file.
	Trust bool
	// Resume lets a paused box go on where it was, with the memory, processors, hosts and ports it
	// had. If it is temporary too, it stays paused, and many can go on from the same moment.
	Resume bool
	// Anew starts the box also if it is paused, and forgets what it was doing.
	Anew bool
	// Memory in MiB and processors, if not what the box has.
	Memory, CPUs uint32
	// AllowHosts can be connected to, with those under them. "*" is the whole internet.
	AllowHosts []string
	// Publish are ports of the machine that get a free port of this computer each.
	Publish []uint16
	// PublishAt has ports of this computer, and those of the machine they lead to.
	PublishAt map[uint16]uint16
	// Share are folders of this computer.
	Share []Folder
}

// Folder is one of this computer, and where it is in the machine.
type Folder struct {
	From, At string
	ReadOnly bool
}

// Machine is a Linux that runs in this process. Any goroutine can use it.
type Machine struct {
	machine uintptr
}

// Create makes the box o.File, which can get as large as size bytes; 0 is 32 GiB. Its file has only
// what is used of them. Memory, CPUs, AllowHosts and PublishAt are kept in it.
func Create(o Options, size uint64) error {
	if err := load(); err != nil {
		return err
	}
	if o.File == "" {
		return errors.New("a box needs a file")
	}
	options := o.c()
	defer lib.OptionsFree(options)
	var why *byte
	return done(lib.Create(options, size, &why), &why)
}

// c is the same for C.
func (o Options) c() uintptr {
	var options uintptr
	if o.File != "" {
		options = lib.Open(o.File)
	} else {
		options = lib.Plain()
	}
	if o.Resume {
		lib.SetResume(options)
	}
	if o.Anew {
		lib.SetAnew(options)
	}
	if o.Temporary {
		lib.SetTemporary(options)
	}
	if o.Trust {
		lib.SetTrust(options)
	}
	if o.Memory != 0 {
		lib.SetMemory(options, o.Memory)
	}
	if o.CPUs != 0 {
		lib.SetCpus(options, o.CPUs)
	}
	for _, host := range o.AllowHosts {
		lib.AllowHost(options, host)
	}
	for _, port := range o.Publish {
		lib.Publish(options, port)
	}
	for from, port := range o.PublishAt {
		lib.PublishAt(options, from, port)
	}
	for _, folder := range o.Share {
		lib.Share(options, folder.From, folder.At, folder.ReadOnly)
	}
	return options
}

// Start starts a machine, and returns when it can run commands.
func Start(o Options) (*Machine, error) {
	if err := load(); err != nil {
		return nil, err
	}
	options := o.c()
	defer lib.OptionsFree(options)
	var why *byte
	machine := lib.Start(options, &why)
	if machine == 0 {
		return nil, reason(why)
	}
	m := &Machine{machine}
	runtime.SetFinalizer(m, func(m *Machine) { lib.MachineFree(m.machine) })
	return m, nil
}

// Port is the one of this computer that leads to port in the machine.
func (m *Machine) Port(port uint16) (int, error) {
	defer runtime.KeepAlive(m)
	var why *byte
	found := lib.Port(m.machine, port, &why)
	if found < 0 {
		return 0, reason(why)
	}
	return int(found), nil
}

// WaitForPort waits until a program in the machine listens on port, where others can reach it.
func (m *Machine) WaitForPort(port uint16, timeout time.Duration) error {
	defer runtime.KeepAlive(m)
	var why *byte
	ms := uint64(timeout.Milliseconds())
	return done(lib.WaitForPort(m.machine, port, ms, &why), &why)
}

// Snapshot keeps what is on the disk of the box now under a name, while the machine goes on.
// Box.Restore makes it that again.
func (m *Machine) Snapshot(name string) error {
	defer runtime.KeepAlive(m)
	var why *byte
	return done(lib.Snapshot(m.machine, name, &why), &why)
}

// Backup is Box.Backup of the box as it is now, while the machine goes on.
func (m *Machine) Backup(place string, keep uint32) (where string, err error) {
	defer runtime.KeepAlive(m)
	var why *byte
	return said(lib.Backup(m.machine, place, keep, &why), &why)
}

// Pause keeps the box as it is now, with the memory and all that runs in it, in its file, and ends
// the machine. With Options.Resume it goes on, also on another computer. If this fails, the machine
// goes on.
func (m *Machine) Pause() error {
	defer runtime.KeepAlive(m)
	var why *byte
	return done(lib.Pause(m.machine, &why), &why)
}

// Resumed are the commands that ran in the box when it was paused, in the order they were started.
// They go on without this, too. After Start their output goes to where Stdout and Stderr say then,
// and Wait waits for them. They are given once.
func (m *Machine) Resumed(ctx context.Context) []*Cmd {
	defer runtime.KeepAlive(m)
	var all []*Cmd
	for {
		process := lib.Resumed(m.machine)
		if process == 0 {
			return all
		}
		cmd := m.Command(ctx)
		cmd.process = process
		args, _ := said(lib.ProcessCommand(process), new(*byte))
		_ = json.Unmarshal([]byte(args), &cmd.Args)
		runtime.SetFinalizer(cmd, func(c *Cmd) { lib.ProcessFree(c.process) })
		all = append(all, cmd)
	}
}

// Stop stops the machine and all that runs in it, and leaves the file of its box complete.
func (m *Machine) Stop() error {
	defer runtime.KeepAlive(m)
	var why *byte
	return done(lib.Stop(m.machine, &why), &why)
}

// Box is the file of one that does not run.
type Box string

// State is what a box is doing.
type State struct {
	// State is "stopped", "running", "paused" or "busy", as one that a machine has.
	State string
	// Since when it runs or is paused, and what the command pocketbox was to run in it.
	Since   time.Time
	Command []string
}

// Snapshot is what a box was at some time.
type Snapshot struct {
	Name string
	Made time.Time
}

// Backup is a copy of a box.
type Backup struct {
	// Where it is, for Fetch.
	Where string `json:"backup"`
	Size  int64
	Made  time.Time
}

// State says what the box is doing.
func (b Box) State() (state State, err error) {
	if err := load(); err != nil {
		return state, err
	}
	var why *byte
	found, err := said(lib.BoxState(string(b), &why), &why)
	err = parse(found, err, &state)
	return state, err
}

// Snapshots are those of the box, the oldest first.
func (b Box) Snapshots() (list []Snapshot, err error) {
	if err := load(); err != nil {
		return list, err
	}
	var why *byte
	found, err := said(lib.BoxSnapshots(string(b), &why), &why)
	err = parse(found, err, &list)
	return list, err
}

// Snapshot keeps what the box is now under a name.
func (b Box) Snapshot(name string) error {
	if err := load(); err != nil {
		return err
	}
	var why *byte
	return done(lib.BoxSnapshot(string(b), name, &why), &why)
}

// DeleteSnapshot forgets the snapshot.
func (b Box) DeleteSnapshot(name string) error {
	if err := load(); err != nil {
		return err
	}
	var why *byte
	return done(lib.BoxDeleteSnapshot(string(b), name, &why), &why)
}

// Restore makes the box what it was, but for its settings. What it is now becomes the snapshot
// "before-restore".
func (b Box) Restore(name string) error {
	if err := load(); err != nil {
		return err
	}
	var why *byte
	return done(lib.BoxRestore(string(b), name, &why), &why)
}

// Backup puts a copy under place, a folder or s3://BUCKET/PATH, into a folder with the name of the
// box, and deletes all but the last keep copies there, or none with 0. It returns where the copy is.
func (b Box) Backup(place string, keep uint32) (where string, err error) {
	if err := load(); err != nil {
		return "", err
	}
	var why *byte
	return said(lib.BoxBackup(string(b), place, keep, &why), &why)
}

// Backups are those at a place, the oldest first.
func Backups(place string) (list []Backup, err error) {
	if err := load(); err != nil {
		return nil, err
	}
	var why *byte
	found, err := said(lib.Backups(place, &why), &why)
	err = parse(found, err, &list)
	return list, err
}

// Fetch gets a backup, or the newest one if from is where those of a box are, to the file to, which
// must not be there yet.
func Fetch(from string, to Box) error {
	if err := load(); err != nil {
		return err
	}
	var why *byte
	_, err := said(lib.Fetch(from, string(to), &why), &why)
	return err
}

// Cmd is a command for a machine, much as one of os/exec.
type Cmd struct {
	Args []string
	// User who runs it, and the folder it starts in: "user" and their home if empty.
	User, Dir string
	// Env has more variables, as "NAME=value".
	Env   []string
	Stdin []byte
	// Stdout and Stderr get what it writes while it runs, at the same time if they are not one.
	Stdout, Stderr io.Writer

	machine *Machine
	context context.Context
	started bool
	// Whether it gets more input while it runs.
	open bool
	// Until Wait frees it.
	lock sync.Mutex
	// Whether its input was closed, maybe before it started.
	closed  bool
	process uintptr
	copies  sync.WaitGroup
	// Those that use the process without the lock.
	writes sync.WaitGroup
	ended  chan struct{}
	// The first error of Stdout or Stderr.
	lost error
}

// Command is one that is killed when the context is done.
func (m *Machine) Command(ctx context.Context, args ...string) *Cmd {
	return &Cmd{Args: args, machine: m, context: ctx}
}

// Run runs a command and returns what it wrote to its output. A status other than 0 is an
// *ExitError.
func (m *Machine) Run(ctx context.Context, args ...string) (string, error) {
	var out bytes.Buffer
	cmd := m.Command(ctx, args...)
	cmd.Stdout = &out
	err := cmd.Run()
	return out.String(), err
}

// ExitError says that a command failed, and what it wrote to its output for errors, if nobody else
// got that.
type ExitError struct {
	Code   int
	Stderr string
}

func (e *ExitError) Error() string {
	return fmt.Sprintf("exit status %d: %s", e.Code, e.Stderr)
}

// Run starts the command and waits for its end.
func (c *Cmd) Run() error {
	if err := c.Start(); err != nil {
		return err
	}
	return c.Wait()
}

// Start starts the command, and lets it run while the program goes on. Wait has to be called.
func (c *Cmd) Start() error {
	if c.started {
		return errors.New("the command was started before")
	}
	if err := c.context.Err(); err != nil {
		return err
	}
	if c.process == 0 {
		if err := c.spawn(); err != nil {
			return err
		}
	}
	// It is freed by Wait from now on.
	runtime.SetFinalizer(c, nil)
	c.follow()
	return nil
}

func (c *Cmd) spawn() error {
	// What a call gets stays where it is until it returns. The last is NULL.
	parts := make([]*byte, len(c.Args)+1)
	for i, arg := range c.Args {
		parts[i] = &append([]byte(arg), 0)[0]
	}
	command := lib.CommandNew(&parts[0])
	defer lib.CommandFree(command)
	if c.User != "" {
		lib.CommandUser(command, c.User)
	}
	if c.Dir != "" {
		lib.CommandFolder(command, c.Dir)
	}
	for _, variable := range c.Env {
		name, value, _ := bytes.Cut([]byte(variable), []byte("="))
		lib.CommandEnv(command, string(name), string(value))
	}
	if len(c.Stdin) > 0 {
		lib.CommandInput(command, unsafe.Pointer(&c.Stdin[0]), uintptr(len(c.Stdin)))
	}
	if c.open {
		lib.CommandOpenInput(command)
	}
	var why *byte
	process := lib.Spawn(c.machine.machine, command, &why)
	runtime.KeepAlive(c.machine)
	if process == 0 {
		return reason(why)
	}
	c.lock.Lock()
	defer c.lock.Unlock()
	c.process = process
	if c.closed {
		lib.ProcessCloseInput(process)
	}
	return nil
}

// follow passes on what the command says, and kills it when the context is done.
func (c *Cmd) follow() {
	c.started = true
	c.ended = make(chan struct{})
	process := c.process
	go func() {
		select {
		case <-c.context.Done():
			c.signal(func() { lib.ProcessKill(c.process) })
		case <-c.ended:
		}
	}()
	out, errs := c.Stdout, c.Stderr
	if out == nil {
		out = io.Discard
	} else if same(out, errs) {
		one := &oneAtATime{to: out}
		out, errs = one, one
	}
	c.copy(out, func(to unsafe.Pointer, size uintptr) uintptr {
		return lib.ProcessRead(process, to, size)
	})
	if errs != nil {
		c.copy(errs, func(to unsafe.Pointer, size uintptr) uintptr {
			return lib.ProcessReadErrors(process, to, size)
		})
	}
}

// same says whether both are one, which gets the output of two goroutines, or may be: two of a type
// that cannot be compared.
func same(a, b io.Writer) (is bool) {
	defer func() {
		if recover() != nil {
			is = true
		}
	}()
	return a == b
}

type oneAtATime struct {
	lock sync.Mutex
	to   io.Writer
}

func (o *oneAtATime) Write(piece []byte) (int, error) {
	o.lock.Lock()
	defer o.lock.Unlock()
	return o.to.Write(piece)
}

func (c *Cmd) copy(to io.Writer, read func(unsafe.Pointer, uintptr) uintptr) {
	c.copies.Add(1)
	go func() {
		defer c.copies.Done()
		piece := make([]byte, 32<<10)
		for {
			count := read(unsafe.Pointer(&piece[0]), uintptr(len(piece)))
			if count == 0 {
				return
			}
			// Goes on without the writer, or the output would be kept.
			written, err := to.Write(piece[:count])
			if err == nil && written < int(count) {
				err = io.ErrShortWrite
			}
			if err != nil {
				to = io.Discard
				c.lock.Lock()
				if c.lost == nil {
					c.lost = err
				}
				c.lock.Unlock()
			}
		}
	}()
}

// StdinPipe is for input while the command runs, after that of Stdin. Close ends it, as Wait does
// not. It has to be called before Start, or for a command of Resumed, whose input goes on if it
// was open.
func (c *Cmd) StdinPipe() (io.WriteCloser, error) {
	if c.started {
		return nil, errors.New("the command was started before")
	}
	c.open = true
	return &pipe{c: c}, nil
}

type pipe struct {
	c *Cmd
	// One after the other, and not while the process is freed.
	lock sync.Mutex
}

func (p *pipe) Write(bytes []byte) (int, error) {
	p.lock.Lock()
	defer p.lock.Unlock()
	// A piece at a time, as the command can end, and be freed, in between.
	written := 0
	for written < len(bytes) {
		piece := bytes[written:min(written+32<<10, len(bytes))]
		if err := p.c.write(piece); err != nil {
			return written, err
		}
		written += len(piece)
	}
	return written, nil
}

func (c *Cmd) write(piece []byte) error {
	c.lock.Lock()
	if c.process == 0 {
		c.lock.Unlock()
		return io.ErrClosedPipe
	}
	process := c.process
	c.writes.Add(1)
	c.lock.Unlock()
	defer c.writes.Done()
	var why *byte
	return done(lib.ProcessWrite(process, unsafe.Pointer(&piece[0]), uintptr(len(piece)), &why), &why)
}

func (p *pipe) Close() error {
	p.c.lock.Lock()
	defer p.c.lock.Unlock()
	p.c.closed = true
	if p.c.process != 0 {
		lib.ProcessCloseInput(p.c.process)
	}
	return nil
}

// Stop asks the command to end, and kills it if it does not within grace. Wait is still to be called.
func (c *Cmd) Stop(grace time.Duration) {
	c.signal(func() { lib.ProcessStop(c.process, uint64(grace.Milliseconds())) })
}

func (c *Cmd) signal(send func()) {
	c.lock.Lock()
	defer c.lock.Unlock()
	if c.process != 0 {
		send()
	}
}

// Wait waits until the command ends, and all it wrote is where it belongs. If that failed, it
// returns the error of the writer, unless the command failed, too.
func (c *Cmd) Wait() error {
	if !c.started || c.process == 0 {
		return errors.New("the command does not run")
	}
	// First, as the library returns below what nobody read.
	c.copies.Wait()
	var why *byte
	output := lib.ProcessWait(c.process, &why)
	close(c.ended)
	c.lock.Lock()
	process := c.process
	c.process = 0
	c.lock.Unlock()
	// They fail now, as it is over.
	c.writes.Wait()
	lib.ProcessFree(process)
	defer lib.OutputFree(output)
	if output != nil && output.code == 0 {
		return c.lost
	}
	if err := c.context.Err(); err != nil {
		lib.StringFree(why)
		return err
	}
	if output == nil {
		return reason(why)
	}
	return &ExitError{int(output.code), string(unsafe.Slice(output.err, output.errSize))}
}

// done is nil, or why the last call failed.
func done(worked bool, why **byte) error {
	if worked {
		return nil
	}
	return reason(*why)
}

// said is the text that a call returned, or why it failed.
func said(what *byte, why **byte) (string, error) {
	if what == nil {
		return "", reason(*why)
	}
	defer lib.StringFree(what)
	return text(what), nil
}

func parse(text string, err error, to any) error {
	if err != nil {
		return err
	}
	return json.Unmarshal([]byte(text), to)
}

func reason(why *byte) error {
	defer lib.StringFree(why)
	return errors.New(text(why))
}
