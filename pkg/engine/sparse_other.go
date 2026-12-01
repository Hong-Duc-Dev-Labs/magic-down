//go:build !windows

package engine

import "os"

// setFileSparse is a no-op on non-Windows platforms where sparse files are
// created implicitly when seeking/truncating past EOF.
func setFileSparse(f *os.File, sparse bool) error {
	return nil
}
