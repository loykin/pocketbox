// Package pocketbox runs a Linux inside a Go program: commands in it, and servers to connect to.
//
// It is a thin layer over the C library of pocketbox. Copy it into your project and change it as
// you like.
package pocketbox

/*
#cgo CFLAGS: -I${SRCDIR}/lib
#cgo darwin LDFLAGS: ${SRCDIR}/lib/libpocketbox_c.a -framework Hypervisor -liconv
#cgo linux LDFLAGS: ${SRCDIR}/lib/libpocketbox_c.a -lgcc_s -lutil -lrt -lpthread -lm -ldl
#cgo windows LDFLAGS: ${SRCDIR}/lib/pocketbox_c.dll
#include <stdlib.h>
#include "pocketbox.h"
*/
import "C"

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"runtime"
	"sync"
	"time"
	"unsafe"
)

// Options say how a machine is to start.
type Options struct {
	// File is a box that `pocketbox new` made. Without it there is nothing but the Linux of
	// pocketbox, with its files in memory.
	File string
	// Temporary forgets at the end what was changed in the box, which many can use at once then.
	Temporary bool
	// Trust lets the box have the hosts and ports it asks for in its file.
	Trust bool
	// Memory in MiB and processors, if not what the box has.
	Memory, CPUs uint32
	// AllowHosts can be connected to, with those under them. "*" is the whole internet.
	AllowHosts []string
	// Publish are ports of the machine that get a free port of this computer each.
	Publish []uint16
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
	machine *C.pocketbox_machine
}

// Start starts a machine, and returns when it can run commands.
func Start(o Options) (*Machine, error) {
	var options *C.pocketbox_options
	if o.File != "" {
		withText(o.File, func(file *C.char) { options = C.pocketbox_open(file) })
	} else {
		options = C.pocketbox_plain()
	}
	defer C.pocketbox_options_free(options)
	if o.Temporary {
		C.pocketbox_set_temporary(options)
	}
	if o.Trust {
		C.pocketbox_set_trust(options)
	}
	if o.Memory != 0 {
		C.pocketbox_set_memory(options, C.uint32_t(o.Memory))
	}
	if o.CPUs != 0 {
		C.pocketbox_set_cpus(options, C.uint32_t(o.CPUs))
	}
	for _, host := range o.AllowHosts {
		withText(host, func(host *C.char) { C.pocketbox_allow_host(options, host) })
	}
	for _, port := range o.Publish {
		C.pocketbox_publish(options, C.uint16_t(port))
	}
	for _, folder := range o.Share {
		withText(folder.From, func(from *C.char) {
			withText(folder.At, func(at *C.char) {
				C.pocketbox_share(options, from, at, C.bool(folder.ReadOnly))
			})
		})
	}
	var why *C.char
	machine := C.pocketbox_start(options, &why)
	if machine == nil {
		return nil, reason(why)
	}
	m := &Machine{machine}
	runtime.SetFinalizer(m, func(m *Machine) { C.pocketbox_machine_free(m.machine) })
	return m, nil
}

// Port is the one of this computer that leads to port in the machine.
func (m *Machine) Port(port uint16) (int, error) {
	defer runtime.KeepAlive(m)
	var why *C.char
	found := C.pocketbox_port(m.machine, C.uint16_t(port), &why)
	if found < 0 {
		return 0, reason(why)
	}
	return int(found), nil
}

// WaitForPort waits until a program in the machine listens on port, where others can reach it.
func (m *Machine) WaitForPort(port uint16, timeout time.Duration) error {
	defer runtime.KeepAlive(m)
	var why *C.char
	ms := C.uint64_t(timeout.Milliseconds())
	if !C.pocketbox_wait_for_port(m.machine, C.uint16_t(port), ms, &why) {
		return reason(why)
	}
	return nil
}

// Stop stops the machine and all that runs in it, and leaves the file of its box complete.
func (m *Machine) Stop() error {
	defer runtime.KeepAlive(m)
	var why *C.char
	if !C.pocketbox_stop(m.machine, &why) {
		return reason(why)
	}
	return nil
}

// Cmd is a command for a machine, much as one of os/exec.
type Cmd struct {
	Args []string
	// User who runs it, and the folder it starts in: "user" and their home if empty.
	User, Dir string
	// Env has more variables, as "NAME=value".
	Env   []string
	Stdin []byte
	// Stdout and Stderr get what it writes while it runs.
	Stdout, Stderr io.Writer

	machine *Machine
	context context.Context
	started bool
	// Until Wait frees it.
	lock    sync.Mutex
	process *C.pocketbox_process
	copies  sync.WaitGroup
	ended   chan struct{}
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
	// An array of C, as Go memory must not lead C to more of it.
	size := C.size_t(unsafe.Sizeof((*C.char)(nil)))
	array := (**C.char)(C.calloc(C.size_t(len(c.Args)+1), size))
	defer C.free(unsafe.Pointer(array))
	parts := unsafe.Slice(array, len(c.Args)+1)
	for i, arg := range c.Args {
		parts[i] = C.CString(arg)
		defer C.free(unsafe.Pointer(parts[i]))
	}
	command := C.pocketbox_command_new(array)
	defer C.pocketbox_command_free(command)
	if c.User != "" {
		withText(c.User, func(name *C.char) { C.pocketbox_command_user(command, name) })
	}
	if c.Dir != "" {
		withText(c.Dir, func(path *C.char) { C.pocketbox_command_folder(command, path) })
	}
	for _, variable := range c.Env {
		name, value, _ := bytes.Cut([]byte(variable), []byte("="))
		withText(string(name), func(name *C.char) {
			withText(string(value), func(value *C.char) {
				C.pocketbox_command_env(command, name, value)
			})
		})
	}
	if len(c.Stdin) > 0 {
		C.pocketbox_command_input(command, unsafe.Pointer(&c.Stdin[0]), C.size_t(len(c.Stdin)))
	}
	var why *C.char
	c.process = C.pocketbox_spawn(c.machine.machine, command, &why)
	runtime.KeepAlive(c.machine)
	if c.process == nil {
		return reason(why)
	}
	c.started = true
	c.ended = make(chan struct{})
	process := c.process
	go func() {
		select {
		case <-c.context.Done():
			c.signal(func() { C.pocketbox_process_kill(c.process) })
		case <-c.ended:
		}
	}()
	out := c.Stdout
	if out == nil {
		out = io.Discard
	}
	c.copy(out, func(to unsafe.Pointer, size C.size_t) C.size_t {
		return C.pocketbox_process_read(process, to, size)
	})
	if c.Stderr != nil {
		c.copy(c.Stderr, func(to unsafe.Pointer, size C.size_t) C.size_t {
			return C.pocketbox_process_read_errors(process, to, size)
		})
	}
	return nil
}

func (c *Cmd) copy(to io.Writer, read func(unsafe.Pointer, C.size_t) C.size_t) {
	c.copies.Add(1)
	go func() {
		defer c.copies.Done()
		piece := make([]byte, 32<<10)
		for {
			count := read(unsafe.Pointer(&piece[0]), C.size_t(len(piece)))
			if count == 0 {
				return
			}
			// Goes on without the writer, or the output would be kept.
			if _, err := to.Write(piece[:count]); err != nil {
				to = io.Discard
			}
		}
	}()
}

// Stop asks the command to end, and kills it if it does not within grace. Wait is still to be called.
func (c *Cmd) Stop(grace time.Duration) {
	c.signal(func() { C.pocketbox_process_stop(c.process, C.uint64_t(grace.Milliseconds())) })
}

func (c *Cmd) signal(send func()) {
	c.lock.Lock()
	defer c.lock.Unlock()
	if c.process != nil {
		send()
	}
}

// Wait waits until the command ends, and all it wrote is where it belongs.
func (c *Cmd) Wait() error {
	if c.process == nil {
		return errors.New("the command does not run")
	}
	// First, as the library returns below what nobody read.
	c.copies.Wait()
	var why *C.char
	output := C.pocketbox_process_wait(c.process, &why)
	close(c.ended)
	c.lock.Lock()
	C.pocketbox_process_free(c.process)
	c.process = nil
	c.lock.Unlock()
	defer C.pocketbox_output_free(output)
	if output != nil && output.code == 0 {
		return nil
	}
	if err := c.context.Err(); err != nil {
		C.pocketbox_string_free(why)
		return err
	}
	if output == nil {
		return reason(why)
	}
	return &ExitError{int(output.code), C.GoStringN(output.err, C.int(output.err_size))}
}

func withText(text string, use func(*C.char)) {
	c := C.CString(text)
	defer C.free(unsafe.Pointer(c))
	use(c)
}

func reason(why *C.char) error {
	defer C.pocketbox_string_free(why)
	return errors.New(C.GoString(why))
}
