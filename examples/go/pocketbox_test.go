package pocketbox

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"fmt"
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

	// The program goes on, whatever Go and the machine do with signals.
	for i := 0; i < 100; i++ {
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
