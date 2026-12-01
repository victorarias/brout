package gateway

import (
	"bytes"
	"errors"
	"fmt"
	"io/fs"
	"maps"
	"os"
	"path/filepath"
	"slices"

	"github.com/BurntSushi/toml"
)

// File returns the store brout serve uses: the config.toml at path. Load
// reads the document from it and refuses true in place of a secret, because
// a file must hold the value. Save rewrites the file with the document and
// the host fields the file already has, listen and [log], through a
// temporary file and a rename, with mode 600. Save drops the file's comments.
// When path is a symbolic link, Save writes the file it points to.
// Errors do not name path; the host adds it.
func File(path string) Store { return fileStore{path} }

type fileStore struct{ path string }

func (f fileStore) Load() (Config, error) {
	data, err := os.ReadFile(f.path)
	if err != nil {
		return Config{}, err
	}
	doc, _, err := ParseTOML(data)
	if err != nil {
		return Config{}, err
	}
	for _, name := range slices.Sorted(maps.Keys(doc.Providers)) {
		p := doc.Providers[name]
		field := "providers." + name
		kept := func(source string) error {
			return &FieldError{Field: source, Message: source + " is true, which keeps a stored secret; a config file must hold the secret itself"}
		}
		if p.APIKey == Kept {
			return Config{}, kept(field + ".api_key")
		}
		for _, h := range slices.Sorted(maps.Keys(p.Headers)) {
			if p.Headers[h] == Kept {
				return Config{}, kept(fmt.Sprintf("%s.headers.%q", field, h))
			}
		}
	}
	return doc, nil
}

func (f fileStore) Save(doc Config) error {
	head, tail, err := f.hostFields()
	if err != nil {
		return err
	}
	var buf bytes.Buffer
	if len(head) > 0 {
		buf.Write(head)
		buf.WriteString("\n")
	}
	buf.Write(doc.TOML())
	if len(tail) > 0 {
		buf.WriteString("\n")
		buf.Write(tail)
	}

	path := f.path
	if target, err := filepath.EvalSymlinks(path); err == nil {
		path = target // keep a link, such as one into a dotfiles repository
	}
	tmp, err := os.CreateTemp(filepath.Dir(path), "."+filepath.Base(path)+".*") // mode 600
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name()) // fails harmlessly once the rename has moved it
	if _, err := tmp.Write(buf.Bytes()); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Sync(); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	return os.Rename(tmp.Name(), path)
}

// hostFields returns the file's listen and [log] as TOML: head goes before
// the document and tail after it. A missing file has none.
func (f fileStore) hostFields() (head, tail []byte, err error) {
	type logTable struct {
		Enabled *bool   `toml:"enabled,omitempty"`
		Dir     *string `toml:"dir,omitempty"`
	}
	var host struct {
		Listen *string   `toml:"listen,omitempty"`
		Log    *logTable `toml:"log,omitempty"`
	}
	if _, err := toml.DecodeFile(f.path, &host); err != nil && !errors.Is(err, fs.ErrNotExist) {
		return nil, nil, err
	}
	var h, t bytes.Buffer
	if host.Listen != nil {
		toml.NewEncoder(&h).Encode(struct {
			Listen *string `toml:"listen"`
		}{host.Listen})
	}
	if host.Log != nil {
		enc := toml.NewEncoder(&t)
		enc.Indent = ""
		enc.Encode(struct {
			Log *logTable `toml:"log"`
		}{host.Log})
	}
	return h.Bytes(), t.Bytes(), nil
}
