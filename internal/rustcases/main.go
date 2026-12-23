// Command rustcases keeps the Rust port in rust/ equal to this Go code.
//
//	go run ./internal/rustcases write
//
// writes what the Go code answers to rust/testdata, where the Rust tests read
// it. TestCasesAreCurrent fails when the Go code no longer answers that.
//
//	go run ./internal/rustcases compare <go brout> <rust brout>
//
// runs both programs on the same requests, recordings of each provider kind
// and commands, and prints every difference.
package main

import (
	"fmt"
	"os"
	"path/filepath"
)

func main() {
	var err error
	switch {
	case len(os.Args) == 2 && os.Args[1] == "write":
		err = write("rust")
	case len(os.Args) == 4 && os.Args[1] == "compare":
		err = compare(os.Args[2], os.Args[3])
	default:
		err = fmt.Errorf("usage: rustcases write | compare <go brout> <rust brout>")
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "rustcases:", err)
		os.Exit(1)
	}
}

func write(dir string) error {
	files, err := generate()
	if err != nil {
		return err
	}
	for name, data := range files {
		path := filepath.Join(dir, name)
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			return err
		}
		if err := os.WriteFile(path, data, 0o644); err != nil {
			return err
		}
	}
	return nil
}
