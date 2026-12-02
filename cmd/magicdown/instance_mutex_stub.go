//go:build !windows

package main

func acquireInstanceMutex() func() {
	return func() {}
}
