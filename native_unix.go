//go:build !windows

package pocketbox

import "github.com/ebitengine/purego"

const suffix = ".so"

func openLibrary(path string) (uintptr, error) {
	return purego.Dlopen(path, purego.RTLD_NOW|purego.RTLD_LOCAL)
}
