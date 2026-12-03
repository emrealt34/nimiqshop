// Command export-badger-to-jsonl streams every key/value pair from an existing
// nimiqshop Go BadgerDB directory into a lossless JSONL file (`badger-dump.jsonl`)
// consumable by `nimiqshop-migrate`.
//
// Usage (run inside the legacy Go backend module so github.com/dgraph-io/badger/v4 resolves):
//
//	go run ../backend-rust/deploy/export-badger-to-jsonl.go \
//	    -badger /var/lib/nimiqshop/badger \
//	    -out /tmp/badger-dump.jsonl
package main

import (
	"bufio"
	"encoding/base64"
	"encoding/json"
	"flag"
	"fmt"
	"log"
	"os"
	"unicode/utf8"

	"github.com/dgraph-io/badger/v4"
)

type dumpLine struct {
	Key      string `json:"key,omitempty"`
	KeyB64   string `json:"key_b64,omitempty"`
	ValueB64 string `json:"value_b64"`
}

func main() {
	badgerDir := flag.String("badger", "", "Path to existing BadgerDB directory (opened read-only)")
	outPath := flag.String("out", "badger-dump.jsonl", "Output JSONL path (use '-' for stdout)")
	flag.Parse()

	if *badgerDir == "" {
		log.Fatal("missing required -badger <dir> flag")
	}

	opts := badger.DefaultOptions(*badgerDir).
		WithReadOnly(true).
		WithLogger(nil)

	db, err := badger.Open(opts)
	if err != nil {
		log.Fatalf("open badgerdb %q: %v", *badgerDir, err)
	}
	defer func() {
		if cerr := db.Close(); cerr != nil {
			log.Printf("warning: close badgerdb: %v", cerr)
		}
	}()

	var outFile *os.File
	if *outPath == "-" {
		outFile = os.Stdout
	} else {
		f, err := os.OpenFile(*outPath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
		if err != nil {
			log.Fatalf("create output %q: %v", *outPath, err)
		}
		defer f.Close()
		outFile = f
	}

	bw := bufio.NewWriterSize(outFile, 1<<20)
	enc := json.NewEncoder(bw)
	enc.SetEscapeHTML(false)

	var exported uint64
	err = db.View(func(txn *badger.Txn) error {
		itOpts := badger.DefaultIteratorOptions
		itOpts.PrefetchValues = true
		itOpts.PrefetchSize = 256
		it := txn.NewIterator(itOpts)
		defer it.Close()

		for it.Rewind(); it.Valid(); it.Next() {
			item := it.Item()
			if item.IsDeletedOrExpired() {
				continue
			}
			key := item.KeyCopy(nil)
			if len(key) == 0 {
				continue
			}
			val, err := item.ValueCopy(nil)
			if err != nil {
				return fmt.Errorf("read value for key %q: %w", string(key), err)
			}

			rec := dumpLine{
				ValueB64: base64.StdEncoding.EncodeToString(val),
			}
			if utf8.Valid(key) {
				rec.Key = string(key)
			} else {
				rec.KeyB64 = base64.StdEncoding.EncodeToString(key)
			}
			if err := enc.Encode(&rec); err != nil {
				return fmt.Errorf("encode jsonl record: %w", err)
			}
			exported++
		}
		return nil
	})
	if err != nil {
		log.Fatalf("export badgerdb: %v", err)
	}
	if err := bw.Flush(); err != nil {
		log.Fatalf("flush output: %v", err)
	}

	log.Printf("exported %d BadgerDB records to %s", exported, *outPath)
}
