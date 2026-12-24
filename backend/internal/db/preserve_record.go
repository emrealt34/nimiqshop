package db

import (
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"sync"

	"github.com/dgraph-io/badger/v4"
)

var knownJSONFieldsCache sync.Map // map[reflect.Type][]string

func knownJSONFields(t reflect.Type) []string {
	if t.Kind() == reflect.Pointer {
		t = t.Elem()
	}
	if cached, ok := knownJSONFieldsCache.Load(t); ok {
		return cached.([]string)
	}
	fields := make([]string, 0, t.NumField())
	for i := 0; i < t.NumField(); i++ {
		f := t.Field(i)
		name := strings.Split(f.Tag.Get("json"), ",")[0]
		if name == "" {
			name = f.Name
		}
		fields = append(fields, name)
	}
	knownJSONFieldsCache.Store(t, fields)
	return fields
}

// marshalPreservingUnknown retains legacy extension fields when a typed order
// is updated. Known omitted fields are removed deliberately: preserving them
// would resurrect cleared addresses, comments or payment flags.
func marshalPreservingUnknown(tx *badger.Txn, key []byte, value any) ([]byte, error) {
	current, err := marshal(value)
	if err != nil {
		return nil, err
	}
	var previous map[string]json.RawMessage
	if err := getJSON(tx, key, &previous); errors.Is(err, ErrNotFound) {
		return current, nil
	} else if err != nil {
		return nil, err
	}
	for _, name := range knownJSONFields(reflect.TypeOf(value)) {
		delete(previous, name)
	}
	// Fast path (99.99% of records): no unknown legacy fields to preserve.
	if len(previous) == 0 {
		return current, nil
	}
	var updated map[string]json.RawMessage
	if err := json.Unmarshal(current, &updated); err != nil {
		return nil, err
	}
	for name, raw := range updated {
		previous[name] = raw
	}
	return json.Marshal(previous)
}
