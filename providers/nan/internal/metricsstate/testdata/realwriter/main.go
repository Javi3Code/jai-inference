// Command realwriter is the relay process under a real kill: it persists
// snapshots through the real metricsstate package with a payload large enough
// that every save's temp-file window is wide, in a tight loop, until the
// parent SIGKILLs it mid-write. The test observes the temp-file window and
// kills the process inside it, then asserts the state file was never torn.
//
// usage: realwriter -path <stateFile> [-counters <n>]
package main

import (
	"flag"
	"fmt"
	"log"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/metricsstate"
)

func main() {
	path := flag.String("path", "", "metrics state file path")
	count := flag.Int("counters", 100_000, "number of counters in each snapshot")
	flag.Parse()
	if *path == "" {
		log.Fatal("realwriter needs -path")
	}

	store, err := metricsstate.Open(*path)
	if err != nil {
		log.Fatalf("open the store: %v", err)
	}

	// A wide payload makes the temp-file window of every save measurable: the
	// parent polls the state directory and kills the moment it appears.
	counters := make(map[string]int64, *count)
	for i := 0; i < *count; i++ {
		counters[fmt.Sprintf("nan_proxy_probe_counter_%06d", i)] = int64(i)
	}
	since := time.Now().UTC()
	for i := 0; ; i++ {
		// Every iteration must write: one counter moves each time, so the
		// change check never suppresses a save.
		counters["nan_proxy_probe_iteration"] = int64(i)
		if _, err := store.SaveIfChanged(counters, since); err != nil {
			log.Fatalf("save iteration %d: %v", i, err)
		}
	}
}
