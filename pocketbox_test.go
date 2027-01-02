package pocketbox

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func start(t *testing.T, o Options) *Machine {
	t.Helper()
	o.Memory = 256
	machine, err := Start(o)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := machine.Stop(); err != nil {
			t.Error(err)
		}
	})
	return machine
}

func TestCommands(t *testing.T) {
	t.Parallel()
	folder := t.TempDir()
	if err := os.WriteFile(filepath.Join(folder, "note"), []byte("from outside"), 0o600); err != nil {
		t.Fatal(err)
	}
	machine := start(t, Options{Share: []Folder{{From: folder, At: "/mnt/here", ReadOnly: true}}})
	ctx := context.Background()

	out, err := machine.Run(ctx, "cat", "/mnt/here/note")
	if out != "from outside" || err != nil {
		t.Fatalf("%q, %v", out, err)
	}
	var exit *ExitError
	_, err = machine.Run(ctx, "sh", "-c", "echo why >&2; exit 3")
	if !errors.As(err, &exit) || exit.Code != 3 || exit.Stderr != "why\n" {
		t.Fatal(err)
	}
	if _, err = machine.Run(ctx, "no-such-program"); err == nil {
		t.Fatal("it ran")
	}

	big := bytes.Repeat([]byte("0123456789abcdef"), 1<<16)
	var back, errs bytes.Buffer
	cmd := machine.Command(ctx, "sh", "-c", "id -un; pwd; echo $A; cat; echo end >&2")
	cmd.User, cmd.Dir, cmd.Env, cmd.Stdin = "root", "/tmp", []string{"A=b=c"}, big
	cmd.Stdout, cmd.Stderr = &back, &errs
	if err := cmd.Run(); err != nil {
		t.Fatal(err)
	}
	if back.String() != "root\n/tmp\nb=c\n"+string(big) || errs.String() != "end\n" {
		t.Fatalf("%d bytes, %q", back.Len(), errs.String())
	}

	// Answers to each line, before the next.
	cmd = machine.Command(ctx, "sh", "-c", "while read a; do echo got $a; done; echo over")
	input, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	answers, answer := io.Pipe()
	cmd.Stdout = answer
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	lines := bufio.NewReader(answers)
	for _, word := range []string{"one", "two"} {
		if _, err := fmt.Fprintln(input, word); err != nil {
			t.Fatal(err)
		}
		if line, err := lines.ReadString('\n'); line != "got "+word+"\n" {
			t.Fatalf("%q, %v", line, err)
		}
	}
	if err := input.Close(); err != nil {
		t.Fatal(err)
	}
	if line, err := lines.ReadString('\n'); line != "over\n" {
		t.Fatalf("%q, %v", line, err)
	}
	if err := cmd.Wait(); err != nil {
		t.Fatal(err)
	}
	if _, err := input.Write([]byte("late")); err == nil {
		t.Fatal("it was written")
	}

	// Closed before the start, it ends after what there was.
	while, enough := context.WithTimeout(ctx, 30*time.Second)
	defer enough()
	cmd = machine.Command(while, "cat")
	cmd.Stdin = []byte("abc")
	var all bytes.Buffer
	cmd.Stdout = &all
	if input, err = cmd.StdinPipe(); err != nil {
		t.Fatal(err)
	}
	if err := input.Close(); err != nil {
		t.Fatal(err)
	}
	if err := cmd.Run(); err != nil || all.String() != "abc" {
		t.Fatalf("%q, %v", all.String(), err)
	}

	// The program goes on, whatever Go and the machine do with signals. Not on Windows: there Go
	// itself may not survive this on new processors, https://go.dev/issue/81238.
	for i := 0; i < 100 && runtime.GOOS != "windows"; i++ {
		func() {
			defer func() {
				if recover() == nil {
					t.Error("no panic")
				}
			}()
			var nothing *Options
			fmt.Fprint(&back, nothing.File)
		}()
		runtime.GC()
	}

	soon, cancel := context.WithTimeout(ctx, 200*time.Millisecond)
	defer cancel()
	since := time.Now()
	if _, err = machine.Run(soon, "sleep", "50"); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatal(err)
	}
	if time.Since(since) > 10*time.Second {
		t.Fatal("it was not killed")
	}
}

// Each test can have a server of its own, at the same time.
func TestServers(t *testing.T) {
	for i := 0; i < 3; i++ {
		i := i
		t.Run(fmt.Sprint(i), func(t *testing.T) {
			t.Parallel()
			machine := start(t, Options{Publish: []uint16{7000}})
			server := machine.Command(context.Background(),
				"nc", "-lk", "-p", "7000", "-e", "sh", "-c", "read a; echo $0: $a", fmt.Sprint(i))
			if err := server.Start(); err != nil {
				t.Fatal(err)
			}
			if err := machine.WaitForPort(7000, 20*time.Second); err != nil {
				t.Fatal(err)
			}
			port, err := machine.Port(7000)
			if err != nil {
				t.Fatal(err)
			}
			connection, err := net.Dial("tcp", fmt.Sprintf("127.0.0.1:%d", port))
			if err != nil {
				t.Fatal(err)
			}
			defer connection.Close()
			fmt.Fprintln(connection, "hello")
			said, err := bufio.NewReader(connection).ReadString('\n')
			if said != fmt.Sprintf("%d: hello\n", i) {
				t.Fatalf("%q, %v", said, err)
			}
			server.Stop(5 * time.Second)
			var exit *ExitError
			if err := server.Wait(); !errors.As(err, &exit) || exit.Code != 128+15 {
				t.Fatal(err)
			}
		})
	}
}

func TestMistakes(t *testing.T) {
	if _, err := Start(Options{File: "no-such-box.qcow2"}); err == nil ||
		!strings.Contains(err.Error(), "no-such-box.qcow2") {
		t.Fatal(err)
	}
	if _, err := Start(Options{Memory: 1}); err == nil {
		t.Fatal("it started")
	}
}

func TestBoxes(t *testing.T) {
	t.Parallel()
	ctx, folder := context.Background(), t.TempDir()
	check := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	file := filepath.Join(folder, "box.qcow2")
	box, options := Box(file), Options{File: file, Memory: 256}
	check(Create(options, 0))
	if Create(options, 0) == nil {
		t.Fatal("it was made twice")
	}
	machine := start(t, options)
	_, err := machine.Run(ctx, "sh", "-c", "echo one > ~/a")
	check(err)
	check(machine.Snapshot("first"))
	_, err = machine.Run(ctx, "sh", "-c", "echo two > ~/a")
	check(err)
	where, err := machine.Backup(folder, 1)
	check(err)
	cmd := machine.Command(ctx, "sh", "-c", "sleep 1; cat ~/a; exit 4")
	check(cmd.Start())
	check(machine.Pause())
	if err := cmd.Wait(); err == nil || !strings.Contains(err.Error(), "paused") {
		t.Fatal(err)
	}
	state, err := box.State()
	if err != nil || state.State != "paused" || time.Since(state.Since) > time.Minute {
		t.Fatal(state, err)
	}
	if _, err := Start(options); err == nil {
		t.Fatal("it forgot what it was doing")
	}

	options.Resume = true
	machine = start(t, options)
	all := machine.Resumed(ctx)
	if len(all) != 1 || all[0].Args[0] != "sh" || len(machine.Resumed(ctx)) != 0 {
		t.Fatal(all)
	}
	var out bytes.Buffer
	all[0].Stdout = &out
	check(all[0].Start())
	var exit *ExitError
	if err := all[0].Wait(); !errors.As(err, &exit) || exit.Code != 4 || out.String() != "two\n" {
		t.Fatal(err, out.String())
	}
	check(machine.Stop())

	check(box.Restore("first"))
	check(box.Snapshot("later"))
	check(box.DeleteSnapshot("first"))
	list, err := box.Snapshots()
	if err != nil || len(list) != 2 || list[1].Name != "later" || list[1].Made.IsZero() {
		t.Fatal(list, err)
	}
	backups, err := Backups(filepath.ToSlash(folder) + "/box")
	if err != nil || len(backups) != 1 || backups[0].Size == 0 {
		t.Fatal(backups, err)
	}
	copied := filepath.Join(folder, "copy.qcow2")
	check(Fetch(where, Box(copied)))
	for file, says := range map[string]string{file: "one\n", copied: "two\n"} {
		out, err := start(t, Options{File: file, Temporary: true}).Run(ctx, "cat", "/home/user/a")
		if out != says || err != nil {
			t.Fatalf("%s: %q, %v", file, out, err)
		}
	}
}

// slow gives others the time to come between.
type slow struct{ bytes.Buffer }

func (s *slow) Write(piece []byte) (int, error) {
	before := s.Len()
	time.Sleep(time.Millisecond)
	if s.Len() != before {
		return 0, errors.New("two write at the same time")
	}
	return s.Buffer.Write(piece)
}

// function is a writer that cannot be compared with another.
type function func([]byte) (int, error)

func (f function) Write(piece []byte) (int, error) { return f(piece) }

type full struct{}

func (full) Write([]byte) (int, error) { return 0, io.ErrShortBuffer }

func TestWriters(t *testing.T) {
	t.Parallel()
	ctx := context.Background()
	machine := start(t, Options{Memory: 256})
	var both slow
	cmd := machine.Command(ctx, "sh", "-c", "for i in $(seq 500); do echo out; echo err >&2; done")
	cmd.Stdout, cmd.Stderr = &both, &both
	if err := cmd.Run(); err != nil || both.Len() != 4000 {
		t.Fatal(err, both.Len())
	}
	both = slow{}
	cmd = machine.Command(ctx, "sh", "-c", "for i in $(seq 500); do echo out; echo err >&2; done")
	cmd.Stdout, cmd.Stderr = function(both.Write), function(both.Write)
	if err := cmd.Run(); err != nil || both.Len() != 4000 {
		t.Fatal(err, both.Len())
	}
	// The command goes on, and whoever waits knows that not all of it is there.
	for _, script := range []string{"seq 100000", "seq 100000 >&2"} {
		cmd := machine.Command(ctx, "sh", "-c", script)
		cmd.Stdout, cmd.Stderr = full{}, full{}
		if err := cmd.Run(); !errors.Is(err, io.ErrShortBuffer) {
			t.Fatal(err)
		}
	}
	cmd = machine.Command(ctx, "sh", "-c", "echo a; exit 3")
	cmd.Stdout = full{}
	var exit *ExitError
	if err := cmd.Run(); !errors.As(err, &exit) || exit.Code != 3 {
		t.Fatal(err)
	}
}
