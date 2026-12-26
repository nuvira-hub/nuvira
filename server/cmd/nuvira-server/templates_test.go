package main

import (
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

// Every NUVIRA_ variable named in the deployment files (deploy/) is read by the
// server: a wrong or removed name would be ignored without a word.
func TestTemplateVariablesExist(t *testing.T) {
	deploy := filepath.Join("..", "..", "..", "deploy")
	if _, err := os.Stat(deploy); err != nil {
		t.Skip("no deploy folder next to the server (its sources alone)")
	}
	name := regexp.MustCompile(`NUVIRA_[A-Z0-9_]*[A-Z0-9]`)

	known := map[string]bool{}
	walk(t, filepath.Join("..", ".."), func(path, text string) {
		if strings.HasSuffix(path, ".go") && !strings.HasSuffix(path, "_test.go") {
			// Only string literals: a name in a comment reads nothing.
			for _, m := range regexp.MustCompile(`"NUVIRA_[A-Z0-9_]+"`).FindAllString(text, -1) {
				known[strings.Trim(m, `"`)] = true
			}
		}
	})
	if !known["NUVIRA_LISTEN"] || !known["NUVIRA_TRUSTED_PROXIES"] {
		t.Fatal("the server's variables were not found in its sources")
	}

	// Variables of NuviraHub Pro named in the open files: read by its modules.
	pro := map[string]bool{"NUVIRA_LICENSE_KEY": true, "NUVIRA_ADMIN_USER": true}
	files := 0
	for _, dir := range []string{"unraid", "truenas", "proxy", "docker-compose.yml", "README.md"} {
		walk(t, filepath.Join(deploy, dir), func(path, text string) {
			files++
			for _, v := range name.FindAllString(text, -1) {
				if !known[v] && !pro[v] {
					t.Errorf("%s: the server does not read %s", path, v)
				}
			}
		})
	}
	if files < 6 {
		t.Errorf("only %d deployment files found", files)
	}
}

func walk(t *testing.T, root string, f func(path, text string)) {
	t.Helper()
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		if strings.HasSuffix(path, ".png") {
			return nil
		}
		text, err := os.ReadFile(path)
		if err == nil {
			f(path, string(text))
		}
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
}
