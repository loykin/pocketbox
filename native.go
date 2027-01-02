package pocketbox

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"sync"
	"unicode"
	"unsafe"

	"github.com/ebitengine/purego"
	"loykin.github.io/pocketbox/native"
)

// The revision of pocketbox.h that is written down below.
const abiVersion = 1

// lib has the functions of crates/pocketbox-c/include/pocketbox.h that are used here, BoxState for
// pocketbox_box_state. What C only passes around is a uintptr. A test compares them with the header.
var lib struct {
	AbiVersion   func() uint32
	CarriesLinux func() bool
	CoreId       func() *byte
	Guest        func() *byte
	Version      func() *byte
	StringFree   func(text *byte)

	Open         func(file string) uintptr
	Plain        func() uintptr
	OptionsFree  func(options uintptr)
	SetTemporary func(options uintptr)
	SetTrust     func(options uintptr)
	SetMemory    func(options uintptr, mib uint32)
	SetCpus      func(options uintptr, count uint32)
	AllowHost    func(options uintptr, host string)
	Publish      func(options uintptr, port uint16)
	PublishAt    func(options uintptr, from, port uint16)
	Share        func(options uintptr, folder, at string, readOnly bool)
	SetResume    func(options uintptr)
	SetAnew      func(options uintptr)

	Create      func(options uintptr, size uint64, why **byte) bool
	Start       func(options uintptr, why **byte) uintptr
	Port        func(machine uintptr, port uint16, why **byte) int32
	WaitForPort func(machine uintptr, port uint16, ms uint64, why **byte) bool
	Snapshot    func(machine uintptr, name string, why **byte) bool
	Backup      func(machine uintptr, place string, keep uint32, why **byte) *byte
	Pause       func(machine uintptr, why **byte) bool
	Resumed     func(machine uintptr) uintptr
	Stop        func(machine uintptr, why **byte) bool
	MachineFree func(machine uintptr)

	CommandNew       func(parts **byte) uintptr
	CommandFree      func(command uintptr)
	CommandUser      func(command uintptr, name string)
	CommandFolder    func(command uintptr, path string)
	CommandEnv       func(command uintptr, name, value string)
	CommandInput     func(command uintptr, bytes unsafe.Pointer, size uintptr)
	CommandOpenInput func(command uintptr)

	Spawn             func(machine, command uintptr, why **byte) uintptr
	ProcessCommand    func(process uintptr) *byte
	ProcessRead       func(process uintptr, to unsafe.Pointer, size uintptr) uintptr
	ProcessReadErrors func(process uintptr, to unsafe.Pointer, size uintptr) uintptr
	ProcessWrite      func(process uintptr, bytes unsafe.Pointer, size uintptr, why **byte) bool
	ProcessCloseInput func(process uintptr)
	ProcessStop       func(process uintptr, grace uint64)
	ProcessKill       func(process uintptr)
	ProcessWait       func(process uintptr, why **byte) *output
	ProcessFree       func(process uintptr)
	OutputFree        func(output *output)

	BoxState          func(file string, why **byte) *byte
	BoxSnapshot       func(file, name string, why **byte) bool
	BoxSnapshots      func(file string, why **byte) *byte
	BoxDeleteSnapshot func(file, name string, why **byte) bool
	BoxRestore        func(file, name string, why **byte) bool
	BoxBackup         func(file, place string, keep uint32, why **byte) *byte
	Backups           func(place string, why **byte) *byte
	Fetch             func(from, to string, why **byte) *byte
}

// output is pocketbox_output.
type output struct {
	code    int32
	out     *byte
	outSize uintptr
	err     *byte
	errSize uintptr
}

var loading struct {
	once sync.Once
	err  error
}

// load has to be called before anything of lib is used. It does its work once.
func load() error {
	loading.once.Do(func() {
		if err := find(); err != nil {
			loading.err = fmt.Errorf("pocketbox: %w", err)
		}
	})
	return loading.err
}

func find() error {
	if len(native.Library) == 0 {
		return fmt.Errorf("there is no library for %s/%s", runtime.GOOS, runtime.GOARCH)
	}
	handle, err := open()
	if err != nil {
		return err
	}
	if err := bind(handle); err != nil {
		return err
	}
	if id := text(lib.CoreId()); lib.AbiVersion() != abiVersion || id != native.CoreID {
		return fmt.Errorf("the library is %s (ABI %d), and not %s (ABI %d)",
			id, lib.AbiVersion(), native.CoreID, abiVersion)
	}
	if !lib.CarriesLinux() {
		return errors.New("the library was built without its Linux")
	}
	return nil
}

// open loads the library from the cache of the user. Where nothing can be kept or loaded from there,
// it is a file for a moment.
func open() (uintptr, error) {
	handle, kept := uintptr(0), errors.New("there is no folder for a cache")
	if folder := cache(); folder != "" {
		var path string
		if path, kept = keep(folder); kept == nil {
			if handle, kept = openLibrary(path); kept == nil {
				return handle, nil
			}
		}
	}
	folder, err := os.MkdirTemp("", "pocketbox")
	if err != nil {
		return 0, errors.Join(kept, err)
	}
	// Windows keeps a library that is in use.
	defer os.RemoveAll(folder)
	path := filepath.Join(folder, "library"+suffix)
	if err := unpack(path); err != nil {
		return 0, errors.Join(kept, err)
	}
	if handle, err = openLibrary(path); err != nil {
		return 0, errors.Join(kept, err)
	}
	return handle, nil
}

// cache is the folder that the command pocketbox uses, too.
func cache() string {
	if folder := os.Getenv("POCKETBOX_CACHE_DIR"); folder != "" {
		return folder
	}
	if runtime.GOOS == "windows" {
		if folder := os.Getenv("LOCALAPPDATA"); folder != "" {
			return filepath.Join(folder, "pocketbox", "cache")
		}
		return ""
	}
	if home := os.Getenv("HOME"); home != "" {
		return filepath.Join(home, ".cache", "pocketbox")
	}
	return ""
}

// keep returns where the library is in the cache, and puts it there if it is not.
func keep(folder string) (string, error) {
	// Windows would look for a relative one elsewhere.
	folder, err := filepath.Abs(filepath.Join(folder, "lib"))
	if err != nil {
		return "", err
	}
	path := filepath.Join(folder, native.SHA256+suffix)
	if right(path) {
		return path, nil
	}
	if err := os.MkdirAll(folder, 0o700); err != nil {
		return "", err
	}
	// In one step, as others may start at the same time.
	part, err := os.MkdirTemp(folder, "new")
	if err != nil {
		return "", err
	}
	defer os.RemoveAll(part)
	whole := filepath.Join(part, "library")
	if err := unpack(whole); err != nil {
		return "", err
	}
	if place(whole, path) == nil || right(path) {
		return path, nil
	}
	// There is one that is not right.
	return path, os.Rename(whole, path)
}

// right says whether the file is the library, and not one that was cut off or changed.
func right(path string) bool {
	file, err := os.Open(path)
	if err != nil {
		return false
	}
	defer file.Close()
	sum := sha256.New()
	_, err = io.Copy(sum, file)
	return err == nil && hex.EncodeToString(sum.Sum(nil)) == native.SHA256
}

func unpack(path string) error {
	packed, err := gzip.NewReader(bytes.NewReader(native.Library))
	if err != nil {
		return err
	}
	file, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o700)
	if err != nil {
		return err
	}
	_, err = io.Copy(file, packed)
	return errors.Join(err, file.Close())
}

// bind looks the functions of lib up.
func bind(handle uintptr) (err error) {
	// That is how purego says that there is none of a name.
	defer func() {
		if why := recover(); why != nil {
			err = fmt.Errorf("the library does not fit: %v", why)
		}
	}()
	all := reflect.ValueOf(&lib).Elem()
	for i := 0; i < all.NumField(); i++ {
		purego.RegisterLibFunc(all.Field(i).Addr().Interface(), handle, symbol(all.Type().Field(i).Name))
	}
	return nil
}

// symbol is pocketbox_box_state for BoxState.
func symbol(name string) string {
	var out strings.Builder
	out.WriteString("pocketbox")
	for _, r := range name {
		if unicode.IsUpper(r) {
			out.WriteByte('_')
		}
		out.WriteRune(unicode.ToLower(r))
	}
	return out.String()
}

// text copies a text of C.
func text(c *byte) string {
	if c == nil {
		return ""
	}
	size := 0
	for *(*byte)(unsafe.Add(unsafe.Pointer(c), size)) != 0 {
		size++
	}
	return string(unsafe.Slice(c, size))
}
