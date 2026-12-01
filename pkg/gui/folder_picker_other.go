//go:build !windows

package gui

import "errors"

func pickFolderDialog(initialDir, title string) (string, error) {
	return "", errors.New("native folder picker is only supported on Windows")
}
