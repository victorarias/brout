package main

import (
	"bytes"
	"os"
	"path/filepath"
	"testing"
)

func TestCasesAreCurrent(t *testing.T) {
	files, err := generate()
	if err != nil {
		t.Fatal(err)
	}
	for name, want := range files {
		got, err := os.ReadFile(filepath.Join("..", "..", "rust", name))
		if err != nil {
			t.Fatal(err)
		}
		if !bytes.Equal(got, want) {
			t.Errorf("rust/%s is not what the Go code answers now; port the change to rust/, then run go run ./internal/rustcases write", name)
		}
	}
}
