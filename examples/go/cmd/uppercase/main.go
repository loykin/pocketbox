package main

import (
	"context"
	"log"
	"os"
	"time"

	"github.com/loykin/pocketbox"
)

func main() {
	if err := run(); err != nil {
		log.Fatal(err)
	}
}

func run() error {
	vm, err := pocketbox.Start(pocketbox.Options{})
	if err != nil {
		return err
	}
	defer vm.Stop()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	cmd := vm.Command(ctx, "tr", "a-z", "A-Z")
	cmd.Stdin = []byte("hello\n")
	cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
	return cmd.Run()
}
