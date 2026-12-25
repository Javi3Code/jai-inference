// Command killwriter stands in for the relay process during the
// kill-window tests: it reproduces the exact on-disk state a real writer
// leaves behind when it is SIGKILLed mid-write — a temp file created with
// the writer's own naming pattern in the writer's own state directory, its
// payload written and synced, and the rename into place never reached — then
// blocks so the parent can kill it while that state is on disk.
//
// It is deliberately stdlib-only and package-agnostic: the test supplies the
// directory, the temp pattern and the payload, so the same helper serves
// every state file the relay persists. (This source mirrors the copy under
// internal/metricsstate/testdata/killwriter; the two packages keep their own
// copy so neither test depends on the other's tree.)
//
// usage: killwriter -dir <stateDir> -pattern <tempPattern> -payload <text> -ready <path>
package main

import (
	"flag"
	"log"
	"os"
)

func main() {
	dir := flag.String("dir", "", "state directory the real writer would use")
	pattern := flag.String("pattern", "", "temp-file pattern the real writer uses")
	payload := flag.String("payload", "", "bytes to write into the temp file")
	ready := flag.String("ready", "", "path of the file to create once the temp file is on disk")
	flag.Parse()
	if *dir == "" || *pattern == "" || *ready == "" {
		log.Fatal("killwriter needs -dir, -pattern and -ready")
	}

	// The temp file is created with the real writer's own pattern in the real
	// state directory — the same os.CreateTemp call the writer makes — and the
	// payload is written and synced but never renamed: this is the mid-write
	// window, byte-for-byte what a crash leaves.
	temp, err := os.CreateTemp(*dir, *pattern)
	if err != nil {
		log.Fatalf("create the temp file: %v", err)
	}
	if _, err := temp.Write([]byte(*payload)); err != nil {
		log.Fatalf("write the payload: %v", err)
	}
	if err := temp.Sync(); err != nil {
		log.Fatalf("sync the payload: %v", err)
	}
	if err := temp.Close(); err != nil {
		log.Fatalf("close the temp file: %v", err)
	}

	// Signal the parent that the torn state is on disk, then block: the parent
	// SIGKILLs this process while the temp file exists and the rename never
	// happens — exactly the window a crash leaves.
	if err := os.WriteFile(*ready, []byte("ready"), 0o600); err != nil {
		log.Fatalf("signal readiness: %v", err)
	}
	select {}
}
