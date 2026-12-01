package engine

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"syscall"
	"time"
)

const (
	// DefaultSegmentConnections is the default per-task connection count.
	DefaultSegmentConnections = 8
	// MaxSegmentConnections is the maximum configurable per-task connection count.
	MaxSegmentConnections = 32
	// DefaultHostLimitTTL is how long a learned per-host connection cap is cached.
	DefaultHostLimitTTL = 24 * time.Hour
	// defaultConnectionResetThreshold is the number of consecutive connection
	// resets required before adaptively lowering a host's connection limit.
	defaultConnectionResetThreshold = 2
)

// ClampSegmentConnections clamps a requested segment/connection count into
// [1, MaxSegmentConnections], defaulting non-positive values to DefaultSegmentConnections.
func ClampSegmentConnections(n int) int {
	if n <= 0 {
		return DefaultSegmentConnections
	}
	if n > MaxSegmentConnections {
		return MaxSegmentConnections
	}
	return n
}

type hostLimitEntry struct {
	maxConns     int
	expiresAt    time.Time
	consecResets int
}

// HostLimitStore learns and caches per-host connection ceilings when servers
// respond with 429/503 throttling or repeated connection resets. All methods
// are safe for concurrent use.
type HostLimitStore struct {
	mu             sync.Mutex
	ttl            time.Duration
	resetThreshold int
	now            func() time.Time
	entries        map[string]*hostLimitEntry
}

// NewHostLimitStore creates a thread-safe per-host adaptive connection limit store.
func NewHostLimitStore(ttl time.Duration) *HostLimitStore {
	if ttl <= 0 {
		ttl = DefaultHostLimitTTL
	}
	return &HostLimitStore{
		ttl:            ttl,
		resetThreshold: defaultConnectionResetThreshold,
		now:            time.Now,
		entries:        make(map[string]*hostLimitEntry),
	}
}

func hostKeyFromURL(rawURL string) string {
	trimmed := strings.TrimSpace(rawURL)
	if trimmed == "" {
		return ""
	}
	u, err := url.Parse(trimmed)
	if err != nil || u.Host == "" {
		return strings.ToLower(trimmed)
	}
	host := strings.ToLower(u.Host)
	if h, p, splitErr := net.SplitHostPort(host); splitErr == nil {
		scheme := strings.ToLower(u.Scheme)
		if (scheme == "http" && p == "80") || (scheme == "https" && p == "443") {
			return h
		}
		return net.JoinHostPort(h, p)
	}
	return host
}

// isThrottleStatus reports whether an HTTP status indicates server-side rate
// limiting or overload that should trigger adaptive connection backoff.
func isThrottleStatus(code int) bool {
	return code == http.StatusTooManyRequests || code == http.StatusServiceUnavailable
}

// isConnectionResetError reports whether err represents a peer-initiated
// connection reset or abrupt drop (excluding local cancellation/timeouts).
func isConnectionResetError(err error) bool {
	if err == nil || errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return false
	}
	if errors.Is(err, syscall.ECONNRESET) || errors.Is(err, syscall.ECONNABORTED) || errors.Is(err, syscall.EPIPE) || errors.Is(err, io.ErrUnexpectedEOF) {
		return true
	}
	msg := strings.ToLower(err.Error())
	return strings.Contains(msg, "connection reset") ||
		strings.Contains(msg, "forcibly closed") ||
		strings.Contains(msg, "broken pipe") ||
		strings.Contains(msg, "unexpected eof")
}

// GetLimit returns the currently active learned connection cap for rawURL's
// host, if one exists and has not expired.
func (s *HostLimitStore) GetLimit(rawURL string) (int, bool) {
	if s == nil {
		return 0, false
	}
	key := hostKeyFromURL(rawURL)
	if key == "" {
		return 0, false
	}
	now := s.now()
	s.mu.Lock()
	defer s.mu.Unlock()

	ent, ok := s.entries[key]
	if !ok || ent.maxConns <= 0 {
		return 0, false
	}
	if !now.Before(ent.expiresAt) {
		delete(s.entries, key)
		return 0, false
	}
	return ent.maxConns, true
}

// EffectiveLimit returns the connection count to use for rawURL, capped by any
// unexpired learned host limit and clamped to [1, MaxSegmentConnections].
func (s *HostLimitStore) EffectiveLimit(rawURL string, requested int) int {
	req := ClampSegmentConnections(requested)
	if limit, ok := s.GetLimit(rawURL); ok && limit < req {
		return limit
	}
	return req
}

// RecordThrottle records a 429/503 response for rawURL's host and adaptively
// halves its allowed connection count (down to a minimum of 1) for TTL.
func (s *HostLimitStore) RecordThrottle(rawURL string, currentConns int) int {
	if s == nil {
		return ClampSegmentConnections(currentConns)
	}
	key := hostKeyFromURL(rawURL)
	if key == "" {
		return ClampSegmentConnections(currentConns)
	}
	now := s.now()
	s.mu.Lock()
	defer s.mu.Unlock()

	return s.reduceLocked(key, currentConns, now)
}

// RecordConnectionReset records a connection reset for rawURL's host. Once
// consecutive resets reach the threshold, the host's connection limit is halved
// and cached for TTL.
func (s *HostLimitStore) RecordConnectionReset(rawURL string, currentConns int) (int, bool) {
	if s == nil {
		return ClampSegmentConnections(currentConns), false
	}
	key := hostKeyFromURL(rawURL)
	if key == "" {
		return ClampSegmentConnections(currentConns), false
	}
	now := s.now()
	s.mu.Lock()
	defer s.mu.Unlock()

	ent := s.getOrCreateLocked(key, now)
	ent.consecResets++
	if ent.consecResets < s.resetThreshold {
		if ent.maxConns > 0 {
			return ent.maxConns, false
		}
		return ClampSegmentConnections(currentConns), false
	}
	return s.reduceLocked(key, currentConns, now), true
}

// RecordSuccess resets the consecutive connection-reset streak for rawURL's host
// without clearing an already learned TTL-bound connection cap.
func (s *HostLimitStore) RecordSuccess(rawURL string) {
	if s == nil {
		return
	}
	key := hostKeyFromURL(rawURL)
	if key == "" {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	if ent, ok := s.entries[key]; ok {
		ent.consecResets = 0
		if ent.maxConns <= 0 {
			delete(s.entries, key)
		}
	}
}

func (s *HostLimitStore) getOrCreateLocked(key string, now time.Time) *hostLimitEntry {
	ent, ok := s.entries[key]
	if ok && ent.maxConns > 0 && !now.Before(ent.expiresAt) {
		delete(s.entries, key)
		ok = false
	}
	if !ok {
		ent = &hostLimitEntry{}
		s.entries[key] = ent
	}
	return ent
}

func (s *HostLimitStore) reduceLocked(key string, currentConns int, now time.Time) int {
	ent := s.getOrCreateLocked(key, now)
	base := ClampSegmentConnections(currentConns)
	if ent.maxConns > 0 && ent.maxConns < base {
		base = ent.maxConns
	}
	next := base / 2
	if next < 1 {
		next = 1
	}
	ent.maxConns = next
	ent.expiresAt = now.Add(s.ttl)
	ent.consecResets = 0
	return next
}
