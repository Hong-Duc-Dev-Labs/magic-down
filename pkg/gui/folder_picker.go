package gui

import (
	"os"
	"path/filepath"
	"strings"
)

// resolveInitialPickerDir walks up initialDir until it finds an existing
// directory on disk, falling back to the user's home directory if needed.
func resolveInitialPickerDir(initialDir string) string {
	dir := strings.TrimSpace(initialDir)
	if dir != "" {
		dir = filepath.Clean(dir)
		for dir != "" && dir != "." {
			if fi, err := os.Stat(dir); err == nil && fi.IsDir() {
				return dir
			}
			parent := filepath.Dir(dir)
			if parent == dir {
				break
			}
			dir = parent
		}
	}
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		if fi, err := os.Stat(home); err == nil && fi.IsDir() {
			return home
		}
	}
	return ""
}
