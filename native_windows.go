package pocketbox

import "syscall"

const suffix = ".dll"

func openLibrary(path string) (uintptr, error) {
	handle, err := syscall.LoadLibrary(path)
	return uintptr(handle), err
}

// place puts the file there in one step, if there is none. Others could not open one for the moment
// in which it takes the place of another.
func place(from, to string) error {
	old, err := syscall.UTF16PtrFromString(from)
	if err != nil {
		return err
	}
	path, err := syscall.UTF16PtrFromString(to)
	if err != nil {
		return err
	}
	return syscall.MoveFile(old, path)
}
