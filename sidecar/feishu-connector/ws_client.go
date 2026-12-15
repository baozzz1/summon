package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/gorilla/websocket"
	lark "github.com/larksuite/oapi-sdk-go/v3"
	larkcore "github.com/larksuite/oapi-sdk-go/v3/core"
	"github.com/larksuite/oapi-sdk-go/v3/event/dispatcher"
	larkws "github.com/larksuite/oapi-sdk-go/v3/ws"
)

const (
	defaultWSPingInterval     = 2 * time.Minute
	defaultWSPingGrace        = 10 * time.Second
	defaultWSWriteTimeout     = 10 * time.Second
	defaultWSBootstrapTimeout = 15 * time.Second
	defaultWSHandshakeTimeout = 15 * time.Second
	defaultWSFragmentTTL      = 30 * time.Second
	defaultWSMaxFragmentSum   = 128
	defaultWSMaxFragmentItems = 256
	maxBootstrapBodyBytes     = 1 << 20
)

const (
	wsReasonPongTimeout     = "pong_timeout"
	wsReasonReadTimeout     = "read_timeout"
	wsReasonPingWriteFailed = "ping_write_failed"
	wsReasonWriteFailed     = "write_failed"
	wsReasonReadError       = "read_error"
	wsReasonConnectFailed   = "connect_failed"
	wsReasonClosed          = "closed"
)

var (
	// Shared transport across reconnects so idle HTTP keep-alive goroutines stay bounded.
	defaultWSHTTPClient = &http.Client{
		Transport: &http.Transport{
			Proxy:                 http.ProxyFromEnvironment,
			MaxIdleConns:          16,
			MaxIdleConnsPerHost:   2,
			IdleConnTimeout:       30 * time.Second,
			TLSHandshakeTimeout:   10 * time.Second,
			ExpectContinueTimeout: time.Second,
		},
	}

	wsURLPattern = regexp.MustCompile(`(?i)\b(?:wss?|https?)://[^\s"'<>]+`)
)

type wsClientConfig struct {
	AppID               string
	AppSecret           string
	Domain              string
	EventHandler        *dispatcher.EventDispatcher
	HTTPClient          *http.Client
	NetDialContext      func(ctx context.Context, network, addr string) (net.Conn, error)
	PingInterval        time.Duration
	PingGrace           time.Duration
	WriteTimeout        time.Duration
	BootstrapTimeout    time.Duration
	HandshakeTimeout    time.Duration
	HandlerDrainTimeout time.Duration
	FragmentTTL         time.Duration
	LogOutput           io.Writer
	OnConnected         func()
	OnError             func(error)
}

type wsSessionResult struct {
	Connected       bool
	Reason          string
	AttemptDuration time.Duration
	ConnectedFor    time.Duration
	LastPongAge     time.Duration
	HasPong         bool
	Err             error
}

type wsClient struct {
	cfg        wsClientConfig
	httpClient *http.Client

	mu      sync.Mutex
	closed  bool
	session *wsSession
	cancel  context.CancelFunc
}

func wsDomainForApp(domain string) string {
	if domain == "larksuite.com" || domain == "open.larksuite.com" {
		return "https://open.larksuite.com"
	}
	return lark.FeishuBaseUrl
}

func newWSClient(cfg wsClientConfig) *wsClient {
	if cfg.Domain == "" {
		cfg.Domain = lark.FeishuBaseUrl
	}
	if cfg.PingInterval <= 0 {
		cfg.PingInterval = defaultWSPingInterval
	}
	if cfg.PingGrace <= 0 {
		cfg.PingGrace = defaultWSPingGrace
	}
	if cfg.WriteTimeout <= 0 {
		cfg.WriteTimeout = defaultWSWriteTimeout
	}
	if cfg.BootstrapTimeout <= 0 {
		cfg.BootstrapTimeout = defaultWSBootstrapTimeout
	}
	if cfg.HandshakeTimeout <= 0 {
		cfg.HandshakeTimeout = defaultWSHandshakeTimeout
	}
	if cfg.HandlerDrainTimeout <= 0 {
		cfg.HandlerDrainTimeout = cfg.WriteTimeout
	}
	if cfg.FragmentTTL <= 0 {
		cfg.FragmentTTL = defaultWSFragmentTTL
	}
	if cfg.LogOutput == nil {
		cfg.LogOutput = os.Stderr
	}
	httpClient := cfg.HTTPClient
	if httpClient == nil {
		httpClient = defaultWSHTTPClient
	}
	return &wsClient{
		cfg:        cfg,
		httpClient: httpClient,
	}
}

// Close immediately cancels any in-flight handshake or active session without acquiring writeMu.
func (c *wsClient) Close() {
	c.mu.Lock()
	c.closed = true
	cancel := c.cancel
	session := c.session
	c.mu.Unlock()

	if cancel != nil {
		cancel()
	}
	if session != nil {
		session.closeWithError(wsReasonClosed, nil)
	}
}

// Run establishes a single WebSocket session, serves until disconnected or canceled,
// waits for all connection goroutines to exit, and drains in-flight handlers within a bounded window.
func (c *wsClient) Run(ctx context.Context) wsSessionResult {
	started := time.Now()
	runCtx, runCancel := context.WithCancel(ctx)
	defer runCancel()

	c.mu.Lock()
	if c.closed {
		c.mu.Unlock()
		return wsSessionResult{Reason: wsReasonClosed, AttemptDuration: time.Since(started)}
	}
	c.cancel = runCancel
	c.mu.Unlock()

	defer func() {
		c.mu.Lock()
		c.cancel = nil
		c.session = nil
		c.mu.Unlock()
	}()

	endpoint, err := c.fetchEndpoint(runCtx)
	if err != nil {
		attemptDur := time.Since(started)
		if runCtx.Err() != nil {
			return wsSessionResult{Reason: wsReasonClosed, AttemptDuration: attemptDur, Err: runCtx.Err()}
		}
		c.reportError(err)
		return wsSessionResult{Reason: wsReasonConnectFailed, AttemptDuration: attemptDur, Err: err}
	}

	conn, serviceID, err := c.dialEndpoint(runCtx, endpoint.Url)
	if err != nil {
		attemptDur := time.Since(started)
		if runCtx.Err() != nil {
			return wsSessionResult{Reason: wsReasonClosed, AttemptDuration: attemptDur, Err: runCtx.Err()}
		}
		c.reportError(err)
		return wsSessionResult{Reason: wsReasonConnectFailed, AttemptDuration: attemptDur, Err: err}
	}

	pingInterval := c.cfg.PingInterval
	if endpoint.ClientConfig != nil && endpoint.ClientConfig.PingInterval > 0 {
		pingInterval = time.Duration(endpoint.ClientConfig.PingInterval) * time.Second
	}

	session := newWSSession(runCtx, conn, serviceID, pingInterval, c.cfg)
	attemptDur := session.connectedAt.Sub(started)

	c.mu.Lock()
	if c.closed {
		c.mu.Unlock()
		session.closeWithError(wsReasonClosed, nil)
		return wsSessionResult{Reason: wsReasonClosed, AttemptDuration: attemptDur}
	}
	c.session = session
	c.mu.Unlock()

	if c.cfg.OnConnected != nil {
		c.cfg.OnConnected()
	}

	res := session.run()
	res.AttemptDuration = attemptDur
	return res
}

func (c *wsClient) reportError(err error) {
	if c.cfg.OnError != nil && err != nil {
		c.cfg.OnError(err)
	}
}

type wsBootstrapErrorResp struct {
	Code int    `json:"code"`
	Msg  string `json:"msg"`
}

func (c *wsClient) fetchEndpoint(ctx context.Context) (*larkws.Endpoint, error) {
	if c.cfg.AppSecret == "" {
		return nil, larkws.NewClientError(
			larkcore.ErrCodeAppSecretAndClientAssertionEmpty,
			"appSecret and clientAssertionProvider cannot be nil",
		)
	}

	requestURL := strings.TrimRight(c.cfg.Domain, "/") + larkws.GenEndpointUri
	body, err := json.Marshal(&larkws.BootstrapRequest{
		AppID:     c.cfg.AppID,
		AppSecret: c.cfg.AppSecret,
	})
	if err != nil {
		return nil, err
	}

	reqCtx, cancel := context.WithTimeout(ctx, c.cfg.BootstrapTimeout)
	defer cancel()

	req, err := http.NewRequestWithContext(reqCtx, http.MethodPost, requestURL, bytes.NewReader(body))
	if err != nil {
		return nil, sanitizeWSError(err, requestURL)
	}
	req.Header.Add("locale", "zh")
	req.Header.Add("Content-Type", "application/json")
	req.Header.Set("User-Agent", larkcore.UserAgent(""))

	resp, err := c.httpClient.Do(req)
	if err != nil {
		return nil, sanitizeWSError(err, requestURL)
	}
	defer resp.Body.Close()

	respBody, err := io.ReadAll(io.LimitReader(resp.Body, maxBootstrapBodyBytes))
	if err != nil {
		return nil, sanitizeWSError(err, requestURL)
	}

	if resp.StatusCode != http.StatusOK {
		serverMsg := "system busy"
		var errResp wsBootstrapErrorResp
		if json.Unmarshal(respBody, &errResp) == nil && errResp.Msg != "" {
			serverMsg = errResp.Msg
		}
		return nil, larkws.NewServerError(resp.StatusCode, serverMsg)
	}

	var endpointResp larkws.EndpointResp
	if err := json.Unmarshal(respBody, &endpointResp); err != nil {
		return nil, err
	}

	switch endpointResp.Code {
	case larkws.OK:
	case larkws.SystemBusy:
		return nil, larkws.NewServerError(endpointResp.Code, "system busy")
	case larkws.InternalError:
		return nil, larkws.NewServerError(endpointResp.Code, endpointResp.Msg)
	default:
		return nil, larkws.NewClientError(endpointResp.Code, endpointResp.Msg)
	}

	if endpointResp.Data == nil || endpointResp.Data.Url == "" {
		return nil, larkws.NewServerError(http.StatusInternalServerError, "endpoint is null")
	}
	return endpointResp.Data, nil
}

func (c *wsClient) dialEndpoint(ctx context.Context, rawURL string) (*websocket.Conn, int32, error) {
	u, err := url.Parse(rawURL)
	if err != nil {
		return nil, 0, sanitizeWSError(err, rawURL)
	}
	serviceIDNum, _ := strconv.ParseInt(u.Query().Get(larkws.ServiceID), 10, 32)

	dialCtx, cancel := context.WithTimeout(ctx, c.cfg.HandshakeTimeout)
	defer cancel()

	dialer := websocket.Dialer{
		Proxy:            http.ProxyFromEnvironment,
		HandshakeTimeout: c.cfg.HandshakeTimeout,
		NetDialContext:   c.cfg.NetDialContext,
	}

	conn, resp, err := dialer.DialContext(dialCtx, rawURL, nil)
	if resp != nil && resp.Body != nil {
		defer resp.Body.Close()
	}
	if err != nil {
		if resp != nil && resp.StatusCode != http.StatusSwitchingProtocols {
			return nil, 0, parseWSHandshakeErr(resp)
		}
		return nil, 0, sanitizeWSError(err, rawURL)
	}
	if resp != nil && resp.StatusCode != http.StatusSwitchingProtocols {
		_ = conn.Close()
		return nil, 0, parseWSHandshakeErr(resp)
	}
	return conn, int32(serviceIDNum), nil
}

func parseWSHandshakeErr(resp *http.Response) error {
	code, _ := strconv.Atoi(resp.Header.Get(larkws.HeaderHandshakeStatus))
	msg := resp.Header.Get(larkws.HeaderHandshakeMsg)
	switch code {
	case larkws.AuthFailed:
		authCode, _ := strconv.Atoi(resp.Header.Get(larkws.HeaderHandshakeAuthErrCode))
		if authCode == larkws.ExceedConnLimit {
			return larkws.NewClientError(code, msg)
		}
		return larkws.NewServerError(code, msg)
	case larkws.Forbidden:
		return larkws.NewClientError(code, msg)
	default:
		return larkws.NewServerError(code, msg)
	}
}

func redactWSURL(raw string) string {
	u, err := url.Parse(raw)
	if err != nil || u.Scheme == "" || u.Host == "" {
		if idx := strings.IndexAny(raw, "?#"); idx >= 0 {
			return raw[:idx]
		}
		return raw
	}
	u.User = nil
	u.RawQuery = ""
	u.Fragment = ""
	return u.String()
}

func sanitizeWSString(s, rawURL string) string {
	if rawURL != "" && strings.Contains(s, rawURL) {
		s = strings.ReplaceAll(s, rawURL, redactWSURL(rawURL))
	}
	return wsURLPattern.ReplaceAllStringFunc(s, redactWSURL)
}

func sanitizeWSError(err error, rawURL string) error {
	if err == nil {
		return nil
	}
	if _, ok := err.(*larkws.ClientError); ok {
		return err
	}
	if _, ok := err.(*larkws.ServerError); ok {
		return err
	}
	msg := sanitizeWSString(err.Error(), rawURL)
	if msg == err.Error() {
		return err
	}
	return errors.New(msg)
}

type wsSession struct {
	ctx                 context.Context
	cancel              context.CancelFunc
	conn                *websocket.Conn
	serviceID           int32
	appID               string
	eventHandler        *dispatcher.EventDispatcher
	logOut              io.Writer
	writeTimeout        time.Duration
	handlerDrainTimeout time.Duration
	pingGrace           time.Duration
	connectedAt         time.Time

	writeMu sync.Mutex

	stateMu        sync.Mutex
	pingInterval   time.Duration
	lastActivityAt time.Time
	lastPongAt     time.Time
	lastPingAt     time.Time
	reason         string
	closeErr       error

	handlerMu      sync.Mutex
	activeHandlers int
	draining       bool
	drainedCh      chan struct{}

	pingNotify chan struct{}
	fragments  *fragmentAssembler
	closeOnce  sync.Once
	connWG     sync.WaitGroup
}

func newWSSession(
	parentCtx context.Context,
	conn *websocket.Conn,
	serviceID int32,
	pingInterval time.Duration,
	cfg wsClientConfig,
) *wsSession {
	ctx, cancel := context.WithCancel(parentCtx)
	now := time.Now()
	return &wsSession{
		ctx:                 ctx,
		cancel:              cancel,
		conn:                conn,
		serviceID:           serviceID,
		appID:               cfg.AppID,
		eventHandler:        cfg.EventHandler,
		logOut:              cfg.LogOutput,
		writeTimeout:        cfg.WriteTimeout,
		handlerDrainTimeout: cfg.HandlerDrainTimeout,
		pingGrace:           cfg.PingGrace,
		connectedAt:         now,
		pingInterval:        pingInterval,
		lastActivityAt:      now,
		pingNotify:          make(chan struct{}, 1),
		fragments:           newFragmentAssembler(cfg.FragmentTTL, defaultWSMaxFragmentSum, defaultWSMaxFragmentItems),
	}
}

func (s *wsSession) run() wsSessionResult {
	s.connWG.Add(3)
	go s.watchContext()
	go s.readLoop()
	go s.pingLoop()

	s.connWG.Wait()
	disconnectedAt := time.Now()
	s.drainHandlers()

	s.stateMu.Lock()
	reason := s.reason
	closeErr := s.closeErr
	lastPongAt := s.lastPongAt
	s.stateMu.Unlock()

	if reason == "" {
		reason = wsReasonClosed
	}
	res := wsSessionResult{
		Connected:    true,
		Reason:       reason,
		ConnectedFor: disconnectedAt.Sub(s.connectedAt),
		Err:          closeErr,
	}
	if !lastPongAt.IsZero() {
		res.HasPong = true
		res.LastPongAge = disconnectedAt.Sub(lastPongAt)
	}
	return res
}

func (s *wsSession) drainHandlers() {
	s.handlerMu.Lock()
	if s.activeHandlers == 0 {
		s.handlerMu.Unlock()
		return
	}
	s.draining = true
	ch := make(chan struct{})
	s.drainedCh = ch
	s.handlerMu.Unlock()

	timer := time.NewTimer(s.handlerDrainTimeout)
	defer timer.Stop()
	select {
	case <-ch:
	case <-timer.C:
	}
}

func (s *wsSession) handlerDone() {
	s.handlerMu.Lock()
	s.activeHandlers--
	if s.activeHandlers == 0 && s.draining && s.drainedCh != nil {
		close(s.drainedCh)
		s.drainedCh = nil
	}
	s.handlerMu.Unlock()
}

func (s *wsSession) watchContext() {
	defer s.connWG.Done()
	<-s.ctx.Done()
	s.closeWithError(wsReasonClosed, s.ctx.Err())
}

// closeWithError closes the underlying net.Conn without touching writeMu,
// unblocking any concurrent ReadMessage or WriteMessage immediately.
func (s *wsSession) closeWithError(reason string, err error) {
	s.stateMu.Lock()
	if s.reason == "" && reason != "" {
		s.reason = reason
		s.closeErr = err
	}
	s.stateMu.Unlock()

	s.closeOnce.Do(func() {
		s.cancel()
		if raw := s.conn.UnderlyingConn(); raw != nil {
			_ = raw.SetDeadline(time.Now())
			_ = raw.Close()
		} else {
			_ = s.conn.Close()
		}
	})
}

func (s *wsSession) livenessTimeoutLocked() time.Duration {
	return 2*s.pingInterval + s.pingGrace
}

func (s *wsSession) currentReadDeadline() time.Time {
	s.stateMu.Lock()
	defer s.stateMu.Unlock()
	return s.lastActivityAt.Add(s.livenessTimeoutLocked())
}

func (s *wsSession) isLivenessExpired(now time.Time) bool {
	s.stateMu.Lock()
	defer s.stateMu.Unlock()
	return !now.Before(s.lastActivityAt.Add(s.livenessTimeoutLocked()))
}

func (s *wsSession) timeoutReason() string {
	s.stateMu.Lock()
	defer s.stateMu.Unlock()
	if !s.lastPingAt.IsZero() && (s.lastPongAt.IsZero() || s.lastPingAt.After(s.lastPongAt)) {
		return wsReasonPongTimeout
	}
	return wsReasonReadTimeout
}

func (s *wsSession) isPingDue(now time.Time) bool {
	s.stateMu.Lock()
	defer s.stateMu.Unlock()
	if s.lastPingAt.IsZero() {
		return true
	}
	return !now.Before(s.lastPingAt.Add(s.pingInterval))
}

func (s *wsSession) nextPingWait(now time.Time) time.Duration {
	s.stateMu.Lock()
	defer s.stateMu.Unlock()

	expireAt := s.lastActivityAt.Add(s.livenessTimeoutLocked())
	nextAt := expireAt
	if !s.lastPingAt.IsZero() {
		pingAt := s.lastPingAt.Add(s.pingInterval)
		if pingAt.Before(nextAt) {
			nextAt = pingAt
		}
	}
	return nextAt.Sub(now)
}

func (s *wsSession) recordPingSent(now time.Time) {
	s.stateMu.Lock()
	s.lastPingAt = now
	s.stateMu.Unlock()
}

func (s *wsSession) recordInboundFrame(now time.Time) {
	s.stateMu.Lock()
	s.lastActivityAt = now
	s.stateMu.Unlock()
}

func (s *wsSession) recordPong(now time.Time, newPingInterval time.Duration) bool {
	s.stateMu.Lock()
	s.lastActivityAt = now
	s.lastPongAt = now
	changed := false
	if newPingInterval > 0 && newPingInterval != s.pingInterval {
		s.pingInterval = newPingInterval
		changed = true
	}
	s.stateMu.Unlock()
	return changed
}

func (s *wsSession) writeFrame(data []byte) error {
	if s.ctx.Err() != nil {
		return s.ctx.Err()
	}
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	if s.ctx.Err() != nil {
		return s.ctx.Err()
	}
	if err := s.conn.SetWriteDeadline(time.Now().Add(s.writeTimeout)); err != nil {
		return err
	}
	return s.conn.WriteMessage(websocket.BinaryMessage, data)
}

func (s *wsSession) pingLoop() {
	defer s.connWG.Done()

	sendPing := func() bool {
		if s.isLivenessExpired(time.Now()) {
			s.closeWithError(s.timeoutReason(), errors.New("websocket liveness timeout"))
			return false
		}
		frame := larkws.NewPingFrame(s.serviceID)
		bs, err := frame.Marshal()
		if err != nil {
			s.closeWithError(wsReasonPingWriteFailed, err)
			return false
		}
		if err := s.writeFrame(bs); err != nil {
			if s.ctx.Err() == nil {
				s.closeWithError(wsReasonPingWriteFailed, sanitizeWSError(err, ""))
			}
			return false
		}
		s.recordPingSent(time.Now())
		return true
	}

	if !sendPing() {
		return
	}

	wait := s.nextPingWait(time.Now())
	if wait < time.Millisecond {
		wait = time.Millisecond
	}
	timer := time.NewTimer(wait)
	defer timer.Stop()

	for {
		select {
		case <-s.ctx.Done():
			return
		case <-s.pingNotify:
			now := time.Now()
			if s.isLivenessExpired(now) {
				s.closeWithError(s.timeoutReason(), errors.New("websocket liveness timeout"))
				return
			}
			if s.isPingDue(now) {
				if !sendPing() {
					return
				}
			}
			wait = s.nextPingWait(time.Now())
			if wait < time.Millisecond {
				wait = time.Millisecond
			}
			timer.Reset(wait)
		case <-timer.C:
			now := time.Now()
			if s.isLivenessExpired(now) {
				s.closeWithError(s.timeoutReason(), errors.New("websocket liveness timeout"))
				return
			}
			if s.isPingDue(now) {
				if !sendPing() {
					return
				}
			}
			wait = s.nextPingWait(time.Now())
			if wait < time.Millisecond {
				wait = time.Millisecond
			}
			timer.Reset(wait)
		}
	}
}

func (s *wsSession) readLoop() {
	defer s.connWG.Done()

	for {
		if s.ctx.Err() != nil {
			return
		}
		if err := s.conn.SetReadDeadline(s.currentReadDeadline()); err != nil {
			if s.ctx.Err() == nil {
				s.closeWithError(wsReasonReadError, sanitizeWSError(err, ""))
			}
			return
		}

		mt, msg, err := s.conn.ReadMessage()
		if err != nil {
			if s.ctx.Err() != nil {
				return
			}
			var netErr net.Error
			if errors.As(err, &netErr) && netErr.Timeout() {
				s.closeWithError(s.timeoutReason(), sanitizeWSError(err, ""))
				return
			}
			s.closeWithError(wsReasonReadError, sanitizeWSError(err, ""))
			return
		}

		if mt != websocket.BinaryMessage {
			continue
		}

		var frame larkws.Frame
		if err := frame.Unmarshal(msg); err != nil {
			continue
		}

		now := time.Now()
		switch larkws.FrameType(frame.Method) {
		case larkws.FrameTypeControl:
			s.handleControlFrame(now, frame)
		case larkws.FrameTypeData:
			s.recordInboundFrame(now)
			s.dispatchDataFrame(now, frame)
		default:
			s.recordInboundFrame(now)
		}
	}
}

func (s *wsSession) handleControlFrame(now time.Time, frame larkws.Frame) {
	hs := larkws.Headers(frame.Headers)
	switch larkws.MessageType(hs.GetString(larkws.HeaderType)) {
	case larkws.MessageTypePong:
		var newInterval time.Duration
		if len(frame.Payload) > 0 {
			var conf larkws.ClientConfig
			if err := json.Unmarshal(frame.Payload, &conf); err == nil && conf.PingInterval > 0 {
				newInterval = time.Duration(conf.PingInterval) * time.Second
			}
		}
		if s.recordPong(now, newInterval) {
			select {
			case s.pingNotify <- struct{}{}:
			default:
			}
		}
	default:
		s.recordInboundFrame(now)
	}
}

func (s *wsSession) dispatchDataFrame(now time.Time, frame larkws.Frame) {
	hs := larkws.Headers(frame.Headers)
	sum := hs.GetInt(larkws.HeaderSum)
	seq := hs.GetInt(larkws.HeaderSeq)
	msgID := hs.GetString(larkws.HeaderMessageID)

	payload := frame.Payload
	if sum > 1 {
		combined, ok := s.fragments.add(now, msgID, sum, seq, payload)
		if !ok {
			return
		}
		payload = combined
	}

	s.handlerMu.Lock()
	s.activeHandlers++
	s.handlerMu.Unlock()
	go func(f larkws.Frame, pl []byte) {
		defer s.handlerDone()
		s.handleDataFrame(f, pl)
	}(frame, payload)
}

func (s *wsSession) handleDataFrame(frame larkws.Frame, payload []byte) {
	defer func() {
		if r := recover(); r != nil {
			sanitized := sanitizeWSString(fmt.Sprint(r), "")
			fmt.Fprintf(s.logOut, "%s [summon-sidecar] websocket event handler panic app=%s: %s\n",
				time.Now().Format("2006/01/02 15:04:05.000000"), s.appID, sanitized)
		}
	}()

	hs := larkws.Headers(frame.Headers)
	msgType := larkws.MessageType(hs.GetString(larkws.HeaderType))

	var (
		rsp interface{}
		err error
	)
	start := time.Now()
	switch msgType {
	case larkws.MessageTypeEvent:
		if s.eventHandler == nil {
			return
		}
		rsp, err = s.eventHandler.Do(s.ctx, payload)
	case larkws.MessageTypeCard:
		return
	default:
		return
	}
	bizRt := time.Since(start).Milliseconds()
	hs.Add(larkws.HeaderBizRt, strconv.FormatInt(bizRt, 10))

	resp := larkws.NewResponseByCode(http.StatusOK)
	if err != nil {
		resp = larkws.NewResponseByCode(http.StatusInternalServerError)
	} else if rsp != nil {
		resp.Data, err = json.Marshal(rsp)
		if err != nil {
			resp = larkws.NewResponseByCode(http.StatusInternalServerError)
		}
	}

	respBytes, err := json.Marshal(resp)
	if err != nil {
		return
	}
	frame.Payload = respBytes
	frame.Headers = hs
	bs, err := frame.Marshal()
	if err != nil {
		return
	}

	if err := s.writeFrame(bs); err != nil && s.ctx.Err() == nil {
		s.closeWithError(wsReasonWriteFailed, sanitizeWSError(err, ""))
	}
}

type fragmentEntry struct {
	parts     [][]byte
	received  []bool
	count     int
	expiresAt time.Time
}

// fragmentAssembler reassembles split WebSocket frames with lazy expiration and no background goroutines.
type fragmentAssembler struct {
	mu       sync.Mutex
	ttl      time.Duration
	maxSum   int
	maxItems int
	entries  map[string]*fragmentEntry
}

func newFragmentAssembler(ttl time.Duration, maxSum, maxItems int) *fragmentAssembler {
	if ttl <= 0 {
		ttl = defaultWSFragmentTTL
	}
	if maxSum <= 1 {
		maxSum = defaultWSMaxFragmentSum
	}
	if maxItems <= 0 {
		maxItems = defaultWSMaxFragmentItems
	}
	return &fragmentAssembler{
		ttl:      ttl,
		maxSum:   maxSum,
		maxItems: maxItems,
		entries:  make(map[string]*fragmentEntry),
	}
}

func (a *fragmentAssembler) add(now time.Time, msgID string, sum, seq int, chunk []byte) ([]byte, bool) {
	if msgID == "" || sum <= 1 || sum > a.maxSum || seq < 0 || seq >= sum {
		return nil, false
	}

	a.mu.Lock()
	defer a.mu.Unlock()

	for key, entry := range a.entries {
		if !now.Before(entry.expiresAt) {
			delete(a.entries, key)
		}
	}

	entry := a.entries[msgID]
	if entry != nil && len(entry.parts) != sum {
		delete(a.entries, msgID)
		entry = nil
	}
	if entry == nil {
		if len(a.entries) >= a.maxItems {
			var oldestKey string
			var oldestExp time.Time
			for key, existing := range a.entries {
				if oldestKey == "" || existing.expiresAt.Before(oldestExp) {
					oldestKey = key
					oldestExp = existing.expiresAt
				}
			}
			if oldestKey != "" {
				delete(a.entries, oldestKey)
			}
		}
		entry = &fragmentEntry{
			parts:    make([][]byte, sum),
			received: make([]bool, sum),
		}
		a.entries[msgID] = entry
	}

	if !entry.received[seq] {
		entry.received[seq] = true
		entry.count++
	}
	entry.parts[seq] = append([]byte(nil), chunk...)
	entry.expiresAt = now.Add(a.ttl)

	if entry.count < sum {
		return nil, false
	}

	delete(a.entries, msgID)
	total := 0
	for _, part := range entry.parts {
		total += len(part)
	}
	out := make([]byte, 0, total)
	for _, part := range entry.parts {
		out = append(out, part...)
	}
	return out, true
}

func formatWSDuration(d time.Duration) string {
	if d <= 0 {
		return "0s"
	}
	if d < time.Second {
		rounded := d.Round(time.Millisecond)
		if rounded <= 0 {
			return "1ms"
		}
		return rounded.String()
	}
	return d.Round(time.Second).String()
}
