// Run from a separate consumer module by scripts/sdk.py.
package main

import (
	"context"
	"fmt"
	"os"

	"github.com/loykin/pocketbox"
)

func check(err error) {
	if err != nil {
		panic(err)
	}
}

func main() {
	fmt.Println(pocketbox.Version(), pocketbox.ABIVersion(), pocketbox.CoreID(), pocketbox.Guest())
	box := pocketbox.Options{
		File:   os.Args[2],
		Memory: 256,
		Share:  []pocketbox.Folder{{From: os.Args[3], At: "/work", ReadOnly: true}},
	}
	if os.Args[1] == "create" {
		check(pocketbox.Create(box, 0))
	}
	vm, err := pocketbox.Start(box)
	check(err)
	marker, err := vm.Run(context.Background(), "cat", "/work/marker")
	check(err)
	if marker != "mounted\n" {
		panic("unexpected mounted file")
	}
	if os.Args[1] == "create" {
		_, err = vm.Run(context.Background(), "sh", "-c", "echo go > ~/note")
	} else {
		var got string
		got, err = vm.Run(context.Background(), "sh", "-c", "cat ~/note")
		if err == nil && got != "go\npython\n" {
			err = fmt.Errorf("unexpected box contents %q", got)
		}
	}
	check(err)
	check(vm.Stop())
}
