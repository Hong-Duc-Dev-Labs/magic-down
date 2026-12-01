package autostart

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

const (
	// AppName is the registry value name under HKCU\Software\Microsoft\Windows\CurrentVersion\Run.
	AppName = "MagicDown"
	// RegistryRunPath is the Windows per-user startup Run key.
	RegistryRunPath = `Software\Microsoft\Windows\CurrentVersion\Run`
	// StartupApprovedRunPath is the Windows Task Manager / Startup Apps override key.
	// When a user disables a Run entry in Task Manager, Windows leaves the Run value
	// intact and writes a REG_BINARY value here whose first byte is odd (e.g. 0x03).
	StartupApprovedRunPath = `Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run`
)

// Store abstracts the underlying OS startup registry so Manager can be unit-tested
// without mutating the host machine's registry.
type Store interface {
	Get(name string) (string, bool, error)
	Set(name, value string) error
	Delete(name string) error
}

// ApprovalStore is an optional Store extension for platforms (Windows) where the OS
// can disable a startup entry separately from the Run key (StartupApproved\Run).
type ApprovalStore interface {
	IsApproved(name string) (bool, error)
	ClearApproval(name string) error
}

// IsStartupApprovedBytes reports whether a Windows StartupApproved\Run REG_BINARY
// payload represents an enabled entry. An empty payload defaults to enabled;
// otherwise Windows sets bit 0 (odd first byte, e.g. 0x03) when disabled.
func IsStartupApprovedBytes(data []byte) bool {
	return len(data) == 0 || data[0]&1 == 0
}

// Manager manages launch-at-startup registration.
type Manager struct {
	appName  string
	store    Store
	exePath  func() (string, error)
	statPath func(string) (os.FileInfo, error)
}

// NewManager creates a Manager backed by the given Store.
func NewManager(appName string, store Store, exePath func() (string, error)) *Manager {
	if appName == "" {
		appName = AppName
	}
	if exePath == nil {
		exePath = os.Executable
	}
	return &Manager{
		appName: appName,
		store:   store,
		exePath: exePath,
	}
}

// DefaultManager returns a Manager backed by the current OS's native startup store.
func DefaultManager() *Manager {
	m := NewManager(AppName, defaultStore(), os.Executable)
	m.statPath = os.Stat
	return m
}

// FormatCommand builds the startup command line for the executable.
func FormatCommand(exePath string, minimized bool) string {
	cleaned := strings.TrimSpace(strings.Trim(strings.TrimSpace(exePath), `"`))
	if cleaned == "" {
		return ""
	}
	cmd := fmt.Sprintf(`"%s"`, cleaned)
	if minimized {
		cmd += " --minimized"
	}
	return cmd
}

// ParseCommand extracts the executable path and minimized flag from a Run registry value.
func ParseCommand(raw string) (exePath string, minimized bool) {
	s := strings.TrimSpace(raw)
	if s == "" {
		return "", false
	}
	var rest string
	if strings.HasPrefix(s, `"`) {
		end := strings.Index(s[1:], `"`)
		if end >= 0 {
			exePath = s[1 : end+1]
			rest = strings.TrimSpace(s[end+2:])
		} else {
			exePath = strings.Trim(s, `"`)
		}
	} else {
		fields := strings.Fields(s)
		if len(fields) > 0 {
			exePath = fields[0]
			rest = strings.Join(fields[1:], " ")
		}
	}
	for _, arg := range strings.Fields(rest) {
		switch arg {
		case "--minimized", "-minimized", "--tray", "-tray", "--autostart", "-autostart":
			minimized = true
		}
		if minimized {
			break
		}
	}
	return exePath, minimized
}

// Enable registers the current executable to start automatically (minimized to tray)
// and clears any Windows StartupApproved disabled override.
func (m *Manager) Enable() error {
	if m.store == nil {
		return errors.New("autostart store is not available on this platform")
	}
	exe, err := m.exePath()
	if err != nil || strings.TrimSpace(exe) == "" {
		return fmt.Errorf("failed to resolve executable path: %w", err)
	}
	if realPath, err := filepath.EvalSymlinks(exe); err == nil && strings.TrimSpace(realPath) != "" {
		exe = realPath
	}
	if err := m.store.Set(m.appName, FormatCommand(exe, true)); err != nil {
		return err
	}
	if ap, ok := m.store.(ApprovalStore); ok {
		if err := ap.ClearApproval(m.appName); err != nil {
			return err
		}
	}
	return nil
}

// Disable removes the startup registration and any StartupApproved override if present.
func (m *Manager) Disable() error {
	if m.store == nil {
		return errors.New("autostart store is not available on this platform")
	}
	if err := m.store.Delete(m.appName); err != nil {
		return err
	}
	if ap, ok := m.store.(ApprovalStore); ok {
		if err := ap.ClearApproval(m.appName); err != nil {
			return err
		}
	}
	return nil
}

// SetEnabled enables or disables startup registration.
func (m *Manager) SetEnabled(enabled bool) error {
	if enabled {
		return m.Enable()
	}
	return m.Disable()
}

// IsEnabled reports whether a valid, OS-approved startup registration is currently active.
func (m *Manager) IsEnabled() (bool, error) {
	if m.store == nil {
		return false, nil
	}
	val, ok, err := m.store.Get(m.appName)
	if err != nil {
		return false, err
	}
	if !ok || strings.TrimSpace(val) == "" {
		return false, nil
	}
	exe, _ := ParseCommand(val)
	if exe == "" {
		return false, nil
	}
	if m.statPath != nil {
		if _, err := m.statPath(exe); err != nil {
			return false, nil
		}
	}
	if ap, ok := m.store.(ApprovalStore); ok {
		approved, err := ap.IsApproved(m.appName)
		if err != nil {
			return false, err
		}
		if !approved {
			return false, nil
		}
	}
	return true, nil
}

// Package-level convenience helpers using DefaultManager.
func SetEnabled(enabled bool) error { return DefaultManager().SetEnabled(enabled) }
func IsEnabled() (bool, error)      { return DefaultManager().IsEnabled() }
