package pocketbox

import (
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"testing"
	"unsafe"

	"loykin.github.io/pocketbox/native"
)

// No compiler compares them, and a wrong one would be a crash or worse.
func TestFunctionsAreThoseOfTheHeader(t *testing.T) {
	bytes, err := os.ReadFile("crates/pocketbox-c/include/pocketbox.h")
	if err != nil {
		t.Fatal(err)
	}
	header := regexp.MustCompile(`(?s)/\*.*?\*/`).ReplaceAllString(string(bytes), "")
	if !strings.Contains(header, "#define POCKETBOX_ABI_VERSION 1\n") &&
		!strings.Contains(header, "#define POCKETBOX_ABI_VERSION 1\r\n") || abiVersion != 1 {
		t.Error("another revision of the interface")
	}
	declared := map[string][2]string{}
	for _, found := range regexp.MustCompile(`(?m)^([a-z][\w ]*?[ *]+)(pocketbox_\w+)\(([^;]*)\);`).FindAllStringSubmatch(header, -1) {
		declared[found[2]] = [2]string{found[1], found[3]}
	}
	all := reflect.TypeOf(lib)
	for i := 0; i < all.NumField(); i++ {
		name, is := symbol(all.Field(i).Name), all.Field(i).Type
		c, there := declared[name]
		if !there {
			t.Errorf("there is no %s", name)
			continue
		}
		var in, out []reflect.Type
		if c[1] != "void" {
			for _, parameter := range strings.Split(c[1], ",") {
				in = append(in, inGo(t, parameter[:strings.LastIndexAny(parameter, " *")+1], false))
			}
		}
		if strings.TrimSpace(c[0]) != "void" {
			out = append(out, inGo(t, c[0], true))
		}
		if want := reflect.FuncOf(in, out, false); is != want {
			t.Errorf("%s is %v, and here %v", name, want, is)
		}
	}
}

func inGo(t *testing.T, c string, returned bool) reflect.Type {
	c = strings.Join(strings.Fields(strings.ReplaceAll(c, "*", " * ")), " ")
	switch c {
	case "bool":
		return reflect.TypeOf(false)
	case "int32_t":
		return reflect.TypeOf(int32(0))
	case "uint16_t":
		return reflect.TypeOf(uint16(0))
	case "uint32_t":
		return reflect.TypeOf(uint32(0))
	case "uint64_t":
		return reflect.TypeOf(uint64(0))
	case "size_t":
		return reflect.TypeOf(uintptr(0))
	case "void *", "const void *":
		return reflect.TypeOf(unsafe.Pointer(nil))
	case "char * *", "const char * const *":
		return reflect.TypeOf((**byte)(nil))
	case "char *":
		return reflect.TypeOf((*byte)(nil))
	case "const char *":
		if returned {
			return reflect.TypeOf((*byte)(nil))
		}
		return reflect.TypeOf("")
	case "pocketbox_output *":
		return reflect.TypeOf((*output)(nil))
	}
	if !strings.Contains(c, "pocketbox_") || strings.Count(c, "*") != 1 {
		t.Fatalf("what is %q?", c)
	}
	return reflect.TypeOf(uintptr(0))
}

func TestTheLibraryIsKeptOnceAndWhole(t *testing.T) {
	folder := t.TempDir()
	var all sync.WaitGroup
	for i := 0; i < 4; i++ {
		all.Add(1)
		go func() {
			defer all.Done()
			if path, err := keep(folder); err != nil || !right(path) {
				t.Error(path, err)
			}
		}()
	}
	all.Wait()
	files, err := os.ReadDir(filepath.Join(folder, "lib"))
	if err != nil || len(files) != 1 {
		t.Fatal(files, err)
	}
	// One that a crash of the computer left is not loaded.
	path := filepath.Join(folder, "lib", files[0].Name())
	if err := os.Truncate(path, 1000); err != nil {
		t.Fatal(err)
	}
	if again, err := keep(folder); err != nil || again != path || !right(path) {
		t.Fatal(again, err)
	}
}

// Separate applications can start with the same empty cache. Each loads the library
// while the others may still be writing their copies.
func TestConcurrentFirstStarts(t *testing.T) {
	folder := t.TempDir()
	t.Setenv("POCKETBOX_CACHE_DIR", folder)
	var all sync.WaitGroup
	for range 4 {
		all.Go(func() {
			cmd := exec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestSaysWhatItIsMadeOf$")
			if out, err := cmd.CombinedOutput(); err != nil {
				t.Errorf("starting a consumer: %v\n%s", err, out)
			}
		})
	}
	all.Wait()
	dir := filepath.Join(folder, "lib")
	files, err := os.ReadDir(dir)
	if err != nil || len(files) != 1 || files[0].Name() != native.SHA256+suffix ||
		!right(filepath.Join(dir, files[0].Name())) {
		t.Fatal(files, err)
	}
}

func TestNeedsNoPlaceForACache(t *testing.T) {
	file := filepath.Join(t.TempDir(), "file")
	if err := os.WriteFile(file, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("POCKETBOX_CACHE_DIR", filepath.Join(file, "cache"))
	temp := t.TempDir()
	t.Setenv("TMPDIR", temp)
	if _, err := open(); err != nil {
		t.Fatal(err)
	}
	if left, _ := os.ReadDir(temp); len(left) != 0 && runtime.GOOS != "windows" {
		t.Error(left)
	}
}

func TestSaysWhatItIsMadeOf(t *testing.T) {
	if CoreID() != native.CoreID || Version() == "" || ABIVersion() != abiVersion || !strings.HasPrefix(Guest(), "guest-") {
		t.Error(CoreID(), Version(), ABIVersion(), Guest())
	}
}
