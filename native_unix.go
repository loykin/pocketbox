//go:build !windows

package pocketbox

import (
	"os"

	"github.com/ebitengine/purego"
)

const suffix = ".so"

func openLibrary(path string) (uintptr, error) {
	return purego.Dlopen(path, purego.RTLD_NOW|purego.RTLD_LOCAL)
}

// place puts the file there in one step. Who uses one that was there before keeps that.
func place(from, to string) error { return os.Rename(from, to) }
