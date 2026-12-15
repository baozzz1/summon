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
	"net/http/httptest"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/larksuite/oapi-sdk-go/v3/event/dispatcher"
	larkim "github.com/larksuite/oapi-sdk-go/v3/service/im/v1"
	larkws "github.com/larksuite/oapi-sdk-go/v3/ws"
)

type syncBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *syncBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(p)
}

func (b *syncBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

type wsTestSinkConn struct {
	mu      sync.Mutex
	writes  [][]byte
	failErr error
	notify  chan outEvent
}

func newWSTestSinkConn(failErr error) *wsTestSinkConn {
	return &wsTestSinkConn{
		failErr: failErr,
		notify:  make(chan outEvent, 64),
	}
}

func (c *wsTestSinkConn) Read(p []byte) (int, error)  { return 0, io.EOF }
func (c *wsTestSinkConn) Close() error                { return nil }
func (c *wsTestSinkConn) LocalAddr() net.Addr         { return &net.UnixAddr{Name: "test", Net: "unix"} }
func (c *wsTestSinkConn) RemoteAddr() net.Addr        { return &net.UnixAddr{Name: "test", Net: "unix"} }
func (c *wsTestSinkConn) SetDeadline(time.Time) error { return nil }
func (c *wsTestSinkConn) SetReadDeadline(time.Time) error {
	return nil
}
func (c *wsTestSinkConn) SetWriteDeadline(time.Time) error {
	return nil
}

func (c *wsTestSinkConn) Write(p []byte) (int, error) {
	c.mu.Lock()
	failErr := c.failErr
	if failErr == nil {
		cp := append([]byte(nil), p...)
		c.writes = append(c.writes, cp)
	}
	c.mu.Unlock()
	if failErr != nil {
		return 0, failErr
	}
	var ev outEvent
	if json.Unmarshal(p, &ev) == nil {
		select {
		case c.notify <- ev:
		default:
		}
	}
	return len(p), nil
}

func (c *wsTestSinkConn) events() []outEvent {
	c.mu.Lock()
	defer c.mu.Unlock()
	out := make([]outEvent, 0, len(c.writes))
	for _, raw := range c.writes {
		var ev outEvent
		if json.Unmarshal(raw, &ev) == nil {
			out = append(out, ev)
		}
	}
	return out
}

func makeTextMessagePayload(t *testing.T, eventID, msgID, text string) []byte {
	t.Helper()
	contentBytes, err := json.Marshal(map[string]string{"text": text})
	if err != nil {
		t.Fatalf("marshal content: %v", err)
	}
	payload, err := json.Marshal(map[string]interface{}{
		"schema": "2.0",
		"header": map[string]interface{}{
			"event_id":    eventID,
			"event_type":  "im.message.receive_v1",
			"app_id":      "cli_test",
			"tenant_key":  "tenant_test",
			"create_time": "1710000000000",
		},
		"event": map[string]interface{}{
			"sender": map[string]interface{}{
				"sender_id": map[string]interface{}{
					"open_id":  "ou_test_sender",
					"union_id": "on_test_sender",
				},
				"sender_type": "user",
			},
			"message": map[string]interface{}{
				"message_id":   msgID,
				"chat_id":      "oc_test_chat",
				"chat_type":    "p2p",
				"message_type": "text",
				"content":      string(contentBytes),
				"create_time":  "1710000000000",
			},
		},
	})
	if err != nil {
		t.Fatalf("marshal event payload: %v", err)
	}
	return payload
}

func makeCardActionPayload(t *testing.T, eventID string) []byte {
	t.Helper()
	payload, err := json.Marshal(map[string]interface{}{
		"schema": "2.0",
		"header": map[string]interface{}{
			"event_id":    eventID,
			"event_type":  "card.action.trigger",
			"app_id":      "cli_test",
			"tenant_key":  "tenant_test",
			"create_time": "1710000000000",
		},
		"event": map[string]interface{}{
			"operator": map[string]interface{}{
				"open_id": "ou_test_operator",
			},
			"context": map[string]interface{}{
				"open_message_id": "om_test_card",
				"open_chat_id":    "oc_test_chat",
			},
			"action": map[string]interface{}{
				"tag":   "button",
				"value": map[string]interface{}{"action": "preview_open"},
			},
		},
	})
	if err != nil {
		t.Fatalf("marshal card payload: %v", err)
	}
	return payload
}

func makePongFrameBytes(serviceID int32, cfg *larkws.ClientConfig) ([]byte, error) {
	hs := larkws.Headers{}
	hs.Add(larkws.HeaderType, string(larkws.MessageTypePong))
	var pl []byte
	if cfg != nil {
		var err error
		pl, err = json.Marshal(cfg)
		if err != nil {
			return nil, err
		}
	}
	frame := &larkws.Frame{
		Method:  int32(larkws.FrameTypeControl),
		Service: serviceID,
		Headers: hs,
		Payload: pl,
	}
	return frame.Marshal()
}

func makeDataFrameBytes(msgID string, sum, seq int, payload []byte) ([]byte, error) {
	hs := larkws.Headers{}
	hs.Add(larkws.HeaderType, string(larkws.MessageTypeEvent))
	hs.Add(larkws.HeaderMessageID, msgID)
	hs.Add(larkws.HeaderTraceID, "trace_"+msgID)
	hs.Add(larkws.HeaderSum, strconv.Itoa(sum))
	hs.Add(larkws.HeaderSeq, strconv.Itoa(seq))
	frame := &larkws.Frame{
		SeqID:   1,
		LogID:   1,
		Service: 7,
		Method:  int32(larkws.FrameTypeData),
		Headers: hs,
		Payload: payload,
	}
	return frame.Marshal()
}

func newMockWSServer(
	t *testing.T,
	bootstrapHandler func(w http.ResponseWriter, r *http.Request, wsBaseURL string),
	wsHandler func(connNum int, conn *websocket.Conn, r *http.Request),
) *httptest.Server {
	t.Helper()
	upgrader := websocket.Upgrader{
		CheckOrigin: func(*http.Request) bool { return true },
	}
	var connCount atomic.Int32
	var srv *httptest.Server
	srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		wsBase := "ws" + strings.TrimPrefix(srv.URL, "http")
		switch r.URL.Path {
		case larkws.GenEndpointUri:
			bootstrapHandler(w, r, wsBase)
		case "/ws":
			conn, err := upgrader.Upgrade(w, r, nil)
			if err != nil {
				return
			}
			n := int(connCount.Add(1))
			defer conn.Close()
			wsHandler(n, conn, r)
		default:
			http.NotFound(w, r)
		}
	}))
	return srv
}

// 1. 静默丢 Pong：mock 服务端接收 Ping 不回 Pong -> 约 2 个周期后主动断线并重连恢复，新连接正常收消息。
func TestWSClientSilentPongDropReconnectsAndReceives(t *testing.T) {
	ackCh := make(chan larkws.Frame, 4)
	srv := newMockWSServer(t,
		func(w http.ResponseWriter, r *http.Request, wsBase string) {
			_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
				Code: larkws.OK,
				Data: &larkws.Endpoint{
					Url: wsBase + "/ws?device_id=dev_1&service_id=7",
				},
			})
		},
		func(connNum int, conn *websocket.Conn, r *http.Request) {
			if connNum == 1 {
				// Read and silently drop all Pings without replying Pong.
				for {
					if _, _, err := conn.ReadMessage(); err != nil {
						return
					}
				}
			}
			// Connection #2: reply Pong and push an inbound text message.
			sentEvent := false
			for {
				mt, msg, err := conn.ReadMessage()
				if err != nil {
					return
				}
				if mt != websocket.BinaryMessage {
					continue
				}
				var f larkws.Frame
				if err := f.Unmarshal(msg); err != nil {
					continue
				}
				hs := larkws.Headers(f.Headers)
				if larkws.FrameType(f.Method) == larkws.FrameTypeControl &&
					larkws.MessageType(hs.GetString(larkws.HeaderType)) == larkws.MessageTypePing {
					pong, _ := makePongFrameBytes(f.Service, nil)
					_ = conn.WriteMessage(websocket.BinaryMessage, pong)
					if !sentEvent {
						sentEvent = true
						evPayload := makeTextMessagePayload(t, "ev_after_pong_timeout", "om_after_timeout", "recovered message")
						dataFrame, _ := makeDataFrameBytes("m_recovered", 1, 0, evPayload)
						_ = conn.WriteMessage(websocket.BinaryMessage, dataFrame)
					}
				} else if larkws.FrameType(f.Method) == larkws.FrameTypeData {
					ackCh <- f
				}
			}
		},
	)
	defer srv.Close()

	sinkConn := newWSTestSinkConn(nil)
	sk := &sink{conn: sinkConn}
	logs := &syncBuffer{}

	var mu sync.Mutex
	var results []wsSessionResult
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	loopDone := make(chan struct{})
	go func() {
		defer close(loopDone)
		runAppLoop(ctx, appCfg{AppID: "cli_test", AppSecret: "sec_value"}, sk, appRunOptions{
			Domain:       srv.URL,
			HTTPClient:   srv.Client(),
			PingInterval: 50 * time.Millisecond,
			PingGrace:    25 * time.Millisecond,
			WriteTimeout: 500 * time.Millisecond,
			BackoffMin:   10 * time.Millisecond,
			BackoffMax:   20 * time.Millisecond,
			LogOutput:    logs,
			OnSessionEnd: func(res wsSessionResult) {
				mu.Lock()
				results = append(results, res)
				mu.Unlock()
			},
		})
	}()

	var gotEvent outEvent
	select {
	case gotEvent = <-sinkConn.notify:
	case <-ctx.Done():
		t.Fatalf("timed out waiting for message after reconnect; logs=%s", logs.String())
	}
	if gotEvent.Type != "message" || gotEvent.Text != "recovered message" {
		t.Fatalf("unexpected delivered event: %+v", gotEvent)
	}

	select {
	case ack := <-ackCh:
		var resp larkws.Response
		if err := json.Unmarshal(ack.Payload, &resp); err != nil {
			t.Fatalf("unmarshal ack payload: %v", err)
		}
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("want ack 200, got %d", resp.StatusCode)
		}
	case <-ctx.Done():
		t.Fatal("timed out waiting for ACK frame on second connection")
	}

	cancel()
	<-loopDone

	mu.Lock()
	defer mu.Unlock()
	if len(results) < 1 {
		t.Fatalf("expected at least 1 completed session, got %d", len(results))
	}
	first := results[0]
	if !first.Connected || first.Reason != wsReasonPongTimeout {
		t.Fatalf("first session should end with pong_timeout, got %+v", first)
	}
	if first.HasPong {
		t.Fatalf("first session never received Pong, got HasPong=true")
	}
	if first.ConnectedFor < 100*time.Millisecond || first.ConnectedFor > time.Second {
		t.Fatalf("first session duration out of expected ~125ms window: %v", first.ConnectedFor)
	}
	logText := logs.String()
	if !strings.Contains(logText, "reason=pong_timeout") || !strings.Contains(logText, "recover_ms=") {
		t.Fatalf("expected structured disconnect and recovery logs, got:\n%s", logText)
	}
}

type blockingWriteConn struct {
	net.Conn
	blockAfterUpgrade atomic.Bool
	writeEntered      chan struct{}
	enterOnce         sync.Once
	closed            chan struct{}
	closeOnce         sync.Once
}

func (c *blockingWriteConn) Write(p []byte) (int, error) {
	if c.blockAfterUpgrade.Load() {
		c.enterOnce.Do(func() { close(c.writeEntered) })
		<-c.closed
		return 0, net.ErrClosed
	}
	return c.Conn.Write(p)
}

func (c *blockingWriteConn) Close() error {
	c.closeOnce.Do(func() { close(c.closed) })
	return c.Conn.Close()
}

type timeoutNetErr struct{}

func (timeoutNetErr) Error() string   { return "simulated write i/o timeout" }
func (timeoutNetErr) Timeout() bool   { return true }
func (timeoutNetErr) Temporary() bool { return true }

type deadlineWriteConn struct {
	net.Conn
	stallAfterUpgrade atomic.Bool
	mu                sync.Mutex
	writeDeadline     time.Time
	closed            chan struct{}
	closeOnce         sync.Once
}

func (c *deadlineWriteConn) SetWriteDeadline(t time.Time) error {
	c.mu.Lock()
	c.writeDeadline = t
	c.mu.Unlock()
	return c.Conn.SetWriteDeadline(t)
}

func (c *deadlineWriteConn) SetDeadline(t time.Time) error {
	c.mu.Lock()
	c.writeDeadline = t
	c.mu.Unlock()
	return c.Conn.SetDeadline(t)
}

func (c *deadlineWriteConn) Write(p []byte) (int, error) {
	if !c.stallAfterUpgrade.Load() {
		return c.Conn.Write(p)
	}
	c.mu.Lock()
	dl := c.writeDeadline
	c.mu.Unlock()
	if dl.IsZero() {
		<-c.closed
		return 0, net.ErrClosed
	}
	wait := time.Until(dl)
	if wait <= 0 {
		return 0, timeoutNetErr{}
	}
	timer := time.NewTimer(wait)
	defer timer.Stop()
	select {
	case <-c.closed:
		return 0, net.ErrClosed
	case <-timer.C:
		return 0, timeoutNetErr{}
	}
}

func (c *deadlineWriteConn) Close() error {
	c.closeOnce.Do(func() { close(c.closed) })
	return c.Conn.Close()
}

// 2a. 写阻塞与 Close() 不死锁：模拟写路径持有 writeMu 阻塞时调用 Close() 立即返回且会话收敛。
func TestWSClientCloseDoesNotDeadlockDuringBlockedWrite(t *testing.T) {
	srv := newMockWSServer(t,
		func(w http.ResponseWriter, r *http.Request, wsBase string) {
			_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
				Code: larkws.OK,
				Data: &larkws.Endpoint{Url: wsBase + "/ws?device_id=dev_block&service_id=7"},
			})
		},
		func(connNum int, conn *websocket.Conn, r *http.Request) {
			for {
				if _, _, err := conn.ReadMessage(); err != nil {
					return
				}
			}
		},
	)
	defer srv.Close()

	var wrapped *blockingWriteConn
	var wrapMu sync.Mutex

	cli := newWSClient(wsClientConfig{
		AppID:        "cli_test",
		AppSecret:    "sec_value",
		Domain:       srv.URL,
		HTTPClient:   srv.Client(),
		PingInterval: 200 * time.Millisecond,
		PingGrace:    50 * time.Millisecond,
		WriteTimeout: 5 * time.Second,
		NetDialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
			raw, err := (&net.Dialer{}).DialContext(ctx, network, addr)
			if err != nil {
				return nil, err
			}
			bw := &blockingWriteConn{
				Conn:         raw,
				writeEntered: make(chan struct{}),
				closed:       make(chan struct{}),
			}
			wrapMu.Lock()
			wrapped = bw
			wrapMu.Unlock()
			return bw, nil
		},
		OnConnected: func() {
			wrapMu.Lock()
			if wrapped != nil {
				wrapped.blockAfterUpgrade.Store(true)
			}
			wrapMu.Unlock()
		},
	})

	runDone := make(chan wsSessionResult, 1)
	go func() {
		runDone <- cli.Run(context.Background())
	}()

	// Wait until pingLoop enters the blocked Write() while holding writeMu.
	deadline := time.After(2 * time.Second)
	for {
		wrapMu.Lock()
		bw := wrapped
		wrapMu.Unlock()
		if bw != nil {
			select {
			case <-bw.writeEntered:
				goto entered
			case <-deadline:
				t.Fatal("timed out waiting for Write to block")
			}
		}
		select {
		case <-deadline:
			t.Fatal("timed out waiting for dial")
		case <-time.After(5 * time.Millisecond):
		}
	}

entered:
	closeDone := make(chan struct{})
	startClose := time.Now()
	go func() {
		cli.Close()
		close(closeDone)
	}()

	select {
	case <-closeDone:
		if elapsed := time.Since(startClose); elapsed > 200*time.Millisecond {
			t.Fatalf("Close() took too long during blocked write: %v", elapsed)
		}
	case <-time.After(500 * time.Millisecond):
		t.Fatal("Close() deadlocked while Write held writeMu")
	}

	select {
	case res := <-runDone:
		if !res.Connected || res.Reason != wsReasonClosed {
			t.Fatalf("unexpected result after Close: %+v", res)
		}
	case <-time.After(time.Second):
		t.Fatal("Run() did not converge after Close()")
	}
}

// 2b. Ping 写超时失败主动触发断线重连，且新连接正常收消息。
func TestWSClientPingWriteFailureTriggersDisconnectAndReconnect(t *testing.T) {
	srv := newMockWSServer(t,
		func(w http.ResponseWriter, r *http.Request, wsBase string) {
			_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
				Code: larkws.OK,
				Data: &larkws.Endpoint{Url: wsBase + "/ws?device_id=dev_wt&service_id=7"},
			})
		},
		func(connNum int, conn *websocket.Conn, r *http.Request) {
			sent := false
			for {
				mt, msg, err := conn.ReadMessage()
				if err != nil {
					return
				}
				if connNum == 1 || mt != websocket.BinaryMessage {
					continue
				}
				var f larkws.Frame
				if err := f.Unmarshal(msg); err != nil {
					continue
				}
				hs := larkws.Headers(f.Headers)
				if larkws.FrameType(f.Method) == larkws.FrameTypeControl &&
					larkws.MessageType(hs.GetString(larkws.HeaderType)) == larkws.MessageTypePing {
					pong, _ := makePongFrameBytes(f.Service, nil)
					_ = conn.WriteMessage(websocket.BinaryMessage, pong)
					if !sent {
						sent = true
						ev := makeTextMessagePayload(t, "ev_after_write_fail", "om_write_fail", "after ping write fail")
						df, _ := makeDataFrameBytes("m_wf", 1, 0, ev)
						_ = conn.WriteMessage(websocket.BinaryMessage, df)
					}
				}
			}
		},
	)
	defer srv.Close()

	var dialNum atomic.Int32
	var firstConn *deadlineWriteConn
	var connMu sync.Mutex

	sinkConn := newWSTestSinkConn(nil)
	sk := &sink{conn: sinkConn}
	logs := &syncBuffer{}

	var resMu sync.Mutex
	var results []wsSessionResult
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	loopDone := make(chan struct{})
	go func() {
		defer close(loopDone)
		runAppLoop(ctx, appCfg{AppID: "cli_test", AppSecret: "sec_value"}, sk, appRunOptions{
			Domain:       srv.URL,
			HTTPClient:   srv.Client(),
			PingInterval: 200 * time.Millisecond,
			PingGrace:    50 * time.Millisecond,
			WriteTimeout: 50 * time.Millisecond,
			BackoffMin:   10 * time.Millisecond,
			BackoffMax:   20 * time.Millisecond,
			LogOutput:    logs,
			NetDialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
				raw, err := (&net.Dialer{}).DialContext(ctx, network, addr)
				if err != nil {
					return nil, err
				}
				if dialNum.Add(1) == 1 {
					dw := &deadlineWriteConn{
						Conn:   raw,
						closed: make(chan struct{}),
					}
					connMu.Lock()
					firstConn = dw
					connMu.Unlock()
					return dw, nil
				}
				return raw, nil
			},
			OnConnected: func() {
				connMu.Lock()
				if firstConn != nil {
					firstConn.stallAfterUpgrade.Store(true)
				}
				connMu.Unlock()
			},
			OnSessionEnd: func(res wsSessionResult) {
				resMu.Lock()
				results = append(results, res)
				resMu.Unlock()
			},
		})
	}()

	select {
	case ev := <-sinkConn.notify:
		if ev.Text != "after ping write fail" {
			t.Fatalf("unexpected event: %+v", ev)
		}
	case <-ctx.Done():
		t.Fatalf("timed out waiting for reconnect after ping write failure; logs=%s", logs.String())
	}

	cancel()
	<-loopDone

	resMu.Lock()
	defer resMu.Unlock()
	if len(results) < 1 || results[0].Reason != wsReasonPingWriteFailed {
		t.Fatalf("expected first session to fail with ping_write_failed, got %+v", results)
	}
	if !strings.Contains(logs.String(), "reason=ping_write_failed") {
		t.Fatalf("missing reason=ping_write_failed in logs:\n%s", logs.String())
	}
}

// 3. 正常空闲保活：无业务消息、服务端正常回 Pong，跨多个心跳周期保持单条连接不断。
func TestWSClientIdleKeepAliveAcrossMultipleIntervals(t *testing.T) {
	var connCount atomic.Int32
	var pingCount atomic.Int32

	srv := newMockWSServer(t,
		func(w http.ResponseWriter, r *http.Request, wsBase string) {
			_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
				Code: larkws.OK,
				Data: &larkws.Endpoint{Url: wsBase + "/ws?device_id=dev_idle&service_id=7"},
			})
		},
		func(connNum int, conn *websocket.Conn, r *http.Request) {
			connCount.Add(1)
			for {
				mt, msg, err := conn.ReadMessage()
				if err != nil {
					return
				}
				if mt != websocket.BinaryMessage {
					continue
				}
				var f larkws.Frame
				if err := f.Unmarshal(msg); err != nil {
					continue
				}
				hs := larkws.Headers(f.Headers)
				if larkws.FrameType(f.Method) == larkws.FrameTypeControl &&
					larkws.MessageType(hs.GetString(larkws.HeaderType)) == larkws.MessageTypePing {
					pingCount.Add(1)
					pong, _ := makePongFrameBytes(f.Service, nil)
					_ = conn.WriteMessage(websocket.BinaryMessage, pong)
				}
			}
		},
	)
	defer srv.Close()

	ctx, cancel := context.WithTimeout(context.Background(), 260*time.Millisecond)
	defer cancel()

	cli := newWSClient(wsClientConfig{
		AppID:        "cli_test",
		AppSecret:    "sec_value",
		Domain:       srv.URL,
		HTTPClient:   srv.Client(),
		PingInterval: 35 * time.Millisecond,
		PingGrace:    20 * time.Millisecond,
		WriteTimeout: 500 * time.Millisecond,
	})
	res := cli.Run(ctx)

	if !res.Connected || res.Reason != wsReasonClosed {
		t.Fatalf("expected clean idle keepalive until ctx cancel, got %+v", res)
	}
	if !res.HasPong {
		t.Fatal("expected HasPong=true after normal keepalive")
	}
	if got := connCount.Load(); got != 1 {
		t.Fatalf("expected single persistent connection, got %d", got)
	}
	if got := pingCount.Load(); got < 4 {
		t.Fatalf("expected at least 4 pings across 260ms at 35ms interval, got %d", got)
	}
}

// 4. 服务端动态调整心跳周期：分别验证仅由 bootstrap 下发周期（Pong 无 ClientConfig）
// 以及 Pong payload 动态缩短 bootstrap 周期时，客户端均按新周期发 Ping 并触发超时。
func TestWSClientDynamicPingIntervalFromBootstrapAndPong(t *testing.T) {
	t.Run("bootstrap_ping_interval_applied_without_pong_config", func(t *testing.T) {
		var pingMu sync.Mutex
		var pingTimes []time.Time

		srv := newMockWSServer(t,
			func(w http.ResponseWriter, r *http.Request, wsBase string) {
				_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
					Code: larkws.OK,
					Data: &larkws.Endpoint{
						Url:          wsBase + "/ws?device_id=dev_boot&service_id=7",
						ClientConfig: &larkws.ClientConfig{PingInterval: 1},
					},
				})
			},
			func(connNum int, conn *websocket.Conn, r *http.Request) {
				for {
					mt, msg, err := conn.ReadMessage()
					if err != nil {
						return
					}
					if mt != websocket.BinaryMessage {
						continue
					}
					var f larkws.Frame
					if err := f.Unmarshal(msg); err != nil {
						continue
					}
					hs := larkws.Headers(f.Headers)
					if larkws.FrameType(f.Method) == larkws.FrameTypeControl &&
						larkws.MessageType(hs.GetString(larkws.HeaderType)) == larkws.MessageTypePing {
						pingMu.Lock()
						pingTimes = append(pingTimes, time.Now())
						n := len(pingTimes)
						pingMu.Unlock()
						if n == 1 {
							// Pong carries no ClientConfig; interval must come from bootstrap.
							pong, _ := makePongFrameBytes(f.Service, nil)
							_ = conn.WriteMessage(websocket.BinaryMessage, pong)
						}
					}
				}
			},
		)
		defer srv.Close()

		ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
		defer cancel()

		cli := newWSClient(wsClientConfig{
			AppID:        "cli_test",
			AppSecret:    "sec_value",
			Domain:       srv.URL,
			HTTPClient:   srv.Client(),
			PingInterval: 2 * time.Minute,
			PingGrace:    80 * time.Millisecond,
			WriteTimeout: 500 * time.Millisecond,
		})
		res := cli.Run(ctx)

		if !res.Connected || res.Reason != wsReasonPongTimeout {
			t.Fatalf("expected pong_timeout under bootstrap 1s interval, got %+v", res)
		}
		if !res.HasPong {
			t.Fatal("expected HasPong=true after first Pong")
		}
		if res.ConnectedFor >= 5*time.Second {
			t.Fatalf("timeout did not adopt bootstrap 1s interval (connectedFor=%v)", res.ConnectedFor)
		}

		pingMu.Lock()
		defer pingMu.Unlock()
		if len(pingTimes) < 2 {
			t.Fatalf("expected at least 2 pings under bootstrap 1s interval, got %d", len(pingTimes))
		}
		gap := pingTimes[1].Sub(pingTimes[0])
		if gap < 600*time.Millisecond || gap > 3*time.Second {
			t.Fatalf("expected second ping around 1s after first, got gap=%v", gap)
		}
	})

	t.Run("pong_payload_shortens_bootstrap_interval", func(t *testing.T) {
		var pingMu sync.Mutex
		var pingTimes []time.Time

		srv := newMockWSServer(t,
			func(w http.ResponseWriter, r *http.Request, wsBase string) {
				_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
					Code: larkws.OK,
					Data: &larkws.Endpoint{
						Url:          wsBase + "/ws?device_id=dev_dyn&service_id=7",
						ClientConfig: &larkws.ClientConfig{PingInterval: 10},
					},
				})
			},
			func(connNum int, conn *websocket.Conn, r *http.Request) {
				for {
					mt, msg, err := conn.ReadMessage()
					if err != nil {
						return
					}
					if mt != websocket.BinaryMessage {
						continue
					}
					var f larkws.Frame
					if err := f.Unmarshal(msg); err != nil {
						continue
					}
					hs := larkws.Headers(f.Headers)
					if larkws.FrameType(f.Method) == larkws.FrameTypeControl &&
						larkws.MessageType(hs.GetString(larkws.HeaderType)) == larkws.MessageTypePing {
						pingMu.Lock()
						pingTimes = append(pingTimes, time.Now())
						n := len(pingTimes)
						pingMu.Unlock()
						if n == 1 {
							pong, _ := makePongFrameBytes(f.Service, &larkws.ClientConfig{PingInterval: 1})
							_ = conn.WriteMessage(websocket.BinaryMessage, pong)
						}
					}
				}
			},
		)
		defer srv.Close()

		ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
		defer cancel()

		cli := newWSClient(wsClientConfig{
			AppID:        "cli_test",
			AppSecret:    "sec_value",
			Domain:       srv.URL,
			HTTPClient:   srv.Client(),
			PingInterval: 2 * time.Minute,
			PingGrace:    80 * time.Millisecond,
			WriteTimeout: 500 * time.Millisecond,
		})
		res := cli.Run(ctx)

		if !res.Connected || res.Reason != wsReasonPongTimeout {
			t.Fatalf("expected pong_timeout after dynamic shrink, got %+v", res)
		}
		if !res.HasPong {
			t.Fatal("expected HasPong=true after first Pong")
		}
		if res.ConnectedFor >= 5*time.Second {
			t.Fatalf("timeout did not adopt shortened 1s interval (connectedFor=%v)", res.ConnectedFor)
		}

		pingMu.Lock()
		defer pingMu.Unlock()
		if len(pingTimes) < 2 {
			t.Fatalf("expected at least 2 pings under shortened interval, got %d", len(pingTimes))
		}
		gap := pingTimes[1].Sub(pingTimes[0])
		if gap < 600*time.Millisecond || gap > 3*time.Second {
			t.Fatalf("expected second ping around 1s after first, got gap=%v", gap)
		}
	})
}

// 5. 连续 100 次重连后协程数量不持续增长。
func TestWSClientHundredReconnectsNoGoroutineLeak(t *testing.T) {
	const targetReconnects = 100

	var connCount atomic.Int32
	srv := newMockWSServer(t,
		func(w http.ResponseWriter, r *http.Request, wsBase string) {
			_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
				Code: larkws.OK,
				Data: &larkws.Endpoint{Url: wsBase + "/ws?device_id=dev_100&service_id=7"},
			})
		},
		func(connNum int, conn *websocket.Conn, r *http.Request) {
			connCount.Add(1)
			// Read the initial Ping, optionally reply Pong, then close to drive reconnect.
			_ = conn.SetReadDeadline(time.Now().Add(200 * time.Millisecond))
			if mt, msg, err := conn.ReadMessage(); err == nil && mt == websocket.BinaryMessage {
				var f larkws.Frame
				if f.Unmarshal(msg) == nil {
					pong, _ := makePongFrameBytes(f.Service, nil)
					_ = conn.WriteMessage(websocket.BinaryMessage, pong)
				}
			}
			_ = conn.WriteControl(
				websocket.CloseMessage,
				websocket.FormatCloseMessage(websocket.CloseGoingAway, "churn"),
				time.Now().Add(50*time.Millisecond),
			)
		},
	)

	sinkConn := newWSTestSinkConn(nil)
	sk := &sink{conn: sinkConn}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()

	// Record baseline after server is up.
	runtime.GC()
	time.Sleep(20 * time.Millisecond)
	baseline := runtime.NumGoroutine()

	var sessions atomic.Int32
	var midGoroutines atomic.Int32
	loopDone := make(chan struct{})
	go func() {
		defer close(loopDone)
		runAppLoop(ctx, appCfg{AppID: "cli_test", AppSecret: "sec_value"}, sk, appRunOptions{
			Domain:       srv.URL,
			HTTPClient:   srv.Client(),
			PingInterval: 500 * time.Millisecond,
			PingGrace:    50 * time.Millisecond,
			WriteTimeout: 500 * time.Millisecond,
			BackoffMin:   time.Millisecond,
			BackoffMax:   2 * time.Millisecond,
			LogOutput:    io.Discard,
			OnSessionEnd: func(wsSessionResult) {
				n := sessions.Add(1)
				if n == 20 {
					midGoroutines.Store(int32(runtime.NumGoroutine()))
				}
				if n >= targetReconnects {
					cancel()
				}
			},
		})
	}()

	select {
	case <-loopDone:
	case <-time.After(15 * time.Second):
		t.Fatalf("timed out before reaching %d reconnects (reached %d)", targetReconnects, sessions.Load())
	}
	srv.Close()

	if got := sessions.Load(); got < targetReconnects {
		t.Fatalf("expected at least %d reconnect sessions, got %d", targetReconnects, got)
	}

	var after int
	for i := 0; i < 50; i++ {
		runtime.GC()
		time.Sleep(10 * time.Millisecond)
		after = runtime.NumGoroutine()
		if after <= baseline+6 {
			break
		}
	}
	if after > baseline+6 {
		t.Fatalf("goroutine leak after %d reconnects: baseline=%d mid(20)=%d after=%d",
			targetReconnects, baseline, midGoroutines.Load(), after)
	}
}

// 6. 日志脱敏与结构化指标：带 ticket/access_key 的 WS URL 与消息明文绝不落盘；
// 断线原因、last_pong_age、恢复耗时准确输出，且首次启动建连不误报恢复。
func TestWSClientLogsSanitizedAndStructuredMetrics(t *testing.T) {
	prevLocale := localeSource.Load()
	defer localeSource.Store(prevLocale)

	for _, lang := range []string{"zh-CN", "en"} {
		t.Run(lang, func(t *testing.T) {
			configureLocale(lang, "")

			const (
				accessKeyCanary = "ak_canary_secret_9911"
				ticketCanary    = "tk_canary_secret_8822"
				plaintextCanary = "PLAINTEXT_PAYLOAD_CANARY_7733"
			)

			var bootstrapAttempt atomic.Int32
			srv := newMockWSServer(t,
				func(w http.ResponseWriter, r *http.Request, wsBase string) {
					attempt := bootstrapAttempt.Add(1)
					if attempt == 1 {
						// Point to an unreachable port with secret query params to force dial error.
						_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
							Code: larkws.OK,
							Data: &larkws.Endpoint{
								Url: fmt.Sprintf("ws://127.0.0.1:1/ws?device_id=dev_s&service_id=7&access_key=%s&ticket=%s",
									accessKeyCanary, ticketCanary),
							},
						})
						return
					}
					_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
						Code: larkws.OK,
						Data: &larkws.Endpoint{
							Url: fmt.Sprintf("%s/ws?device_id=dev_s&service_id=7&access_key=%s&ticket=%s",
								wsBase, accessKeyCanary, ticketCanary),
						},
					})
				},
				func(connNum int, conn *websocket.Conn, r *http.Request) {
					if connNum == 1 {
						// First successful connection: reply to Ping #1 with Pong and send a plaintext message,
						// then silently drop subsequent Pings to force pong_timeout with a valid last_pong_age.
						replied := false
						for {
							mt, msg, err := conn.ReadMessage()
							if err != nil {
								return
							}
							if mt != websocket.BinaryMessage {
								continue
							}
							var f larkws.Frame
							if err := f.Unmarshal(msg); err != nil {
								continue
							}
							hs := larkws.Headers(f.Headers)
							if larkws.FrameType(f.Method) == larkws.FrameTypeControl &&
								larkws.MessageType(hs.GetString(larkws.HeaderType)) == larkws.MessageTypePing && !replied {
								replied = true
								pong, _ := makePongFrameBytes(f.Service, nil)
								_ = conn.WriteMessage(websocket.BinaryMessage, pong)
								ev := makeTextMessagePayload(t, "ev_canary", "om_canary", plaintextCanary)
								df, _ := makeDataFrameBytes("m_canary", 1, 0, ev)
								_ = conn.WriteMessage(websocket.BinaryMessage, df)
							}
						}
					}
					// Second successful connection (recovery): just stay open until test cancels.
					for {
						if _, _, err := conn.ReadMessage(); err != nil {
							return
						}
					}
				},
			)
			defer srv.Close()

			sinkConn := newWSTestSinkConn(nil)
			sk := &sink{conn: sinkConn}
			logs := &syncBuffer{}
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()

			var connectCount atomic.Int32
			var firstConnectLogSnapshot string
			loopDone := make(chan struct{})
			go func() {
				defer close(loopDone)
				runAppLoop(ctx, appCfg{AppID: "cli_test", AppSecret: "sec_value"}, sk, appRunOptions{
					Domain:           srv.URL,
					HTTPClient:       srv.Client(),
					PingInterval:     45 * time.Millisecond,
					PingGrace:        20 * time.Millisecond,
					WriteTimeout:     500 * time.Millisecond,
					HandshakeTimeout: 500 * time.Millisecond,
					BackoffMin:       15 * time.Millisecond,
					BackoffMax:       30 * time.Millisecond,
					LogOutput:        logs,
					OnConnected: func() {
						n := connectCount.Add(1)
						if n == 1 {
							firstConnectLogSnapshot = logs.String()
						} else if n == 2 {
							cancel()
						}
					},
				})
			}()

			select {
			case <-loopDone:
			case <-time.After(5 * time.Second):
				t.Fatalf("timed out waiting for reconnect log sequence; logs:\n%s", logs.String())
			}

			// First successful connection must NOT log recover_ms.
			if strings.Contains(firstConnectLogSnapshot, "recover_ms=") {
				t.Fatalf("initial connect must not be logged as recovery:\n%s", firstConnectLogSnapshot)
			}

			allLogs := logs.String()
			for _, forbidden := range []string{accessKeyCanary, ticketCanary, plaintextCanary} {
				if strings.Contains(allLogs, forbidden) {
					t.Fatalf("sensitive canary %q leaked into sidecar logs:\n%s", forbidden, allLogs)
				}
			}

			// Verify error events reported to sink also never contain WS URL secrets.
			for _, ev := range sinkConn.events() {
				if ev.Type == "error" {
					if strings.Contains(ev.Detail, accessKeyCanary) || strings.Contains(ev.Detail, ticketCanary) {
						t.Fatalf("WS URL secret leaked into error event detail: %q", ev.Detail)
					}
				}
			}

			// Verify structured fields for connect_failed, pong_timeout, and recover_ms.
			if !strings.Contains(allLogs, "app=cli_test reason=connect_failed attempt_duration=") ||
				!strings.Contains(allLogs, " retry_in=") {
				t.Fatalf("missing structured connect_failed log:\n%s", allLogs)
			}
			if !strings.Contains(allLogs, "app=cli_test reason=pong_timeout connected_for=") {
				t.Fatalf("missing structured pong_timeout log:\n%s", allLogs)
			}
			// Disconnect happened after Pong #1 was received, so last_pong_age must be a real duration, not "none".
			for _, line := range strings.Split(strings.TrimSpace(allLogs), "\n") {
				if strings.Contains(line, "reason=pong_timeout") && strings.Contains(line, "last_pong_age=none") {
					t.Fatalf("pong_timeout after Pong #1 must record non-none last_pong_age: %s", line)
				}
			}
			if strings.Count(allLogs, "recover_ms=") != 1 {
				t.Fatalf("expected exactly 1 recover_ms log line, got:\n%s", allLogs)
			}
		})
	}
}

// 7. 分片合包 (sum > 1) 与事件 ACK 响应帧 (200/500 + HeaderBizRt + card callback data)。
func TestWSClientFragmentReassemblyAndEventAck(t *testing.T) {
	t.Run("out_of_order_fragments_and_200_ack", func(t *testing.T) {
		ackCh := make(chan larkws.Frame, 4)
		fullPayload := makeTextMessagePayload(t, "ev_frag_1", "om_frag_1", "fragmented hello world payload")
		p1 := len(fullPayload) / 3
		p2 := (2 * len(fullPayload)) / 3
		chunks := [][]byte{fullPayload[:p1], fullPayload[p1:p2], fullPayload[p2:]}

		srv := newMockWSServer(t,
			func(w http.ResponseWriter, r *http.Request, wsBase string) {
				_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
					Code: larkws.OK,
					Data: &larkws.Endpoint{Url: wsBase + "/ws?device_id=dev_frag&service_id=7"},
				})
			},
			func(connNum int, conn *websocket.Conn, r *http.Request) {
				// Deliver fragments out of order: seq 2, seq 0, seq 1.
				for _, seq := range []int{2, 0, 1} {
					df, _ := makeDataFrameBytes("msg_split_1", 3, seq, chunks[seq])
					_ = conn.WriteMessage(websocket.BinaryMessage, df)
				}
				// Also send a card action event expecting 200 + toast data.
				cardDF, _ := makeDataFrameBytes("msg_card_1", 1, 0, makeCardActionPayload(t, "ev_card_1"))
				_ = conn.WriteMessage(websocket.BinaryMessage, cardDF)

				for {
					mt, msg, err := conn.ReadMessage()
					if err != nil {
						return
					}
					if mt != websocket.BinaryMessage {
						continue
					}
					var f larkws.Frame
					if err := f.Unmarshal(msg); err != nil {
						continue
					}
					if larkws.FrameType(f.Method) == larkws.FrameTypeData {
						ackCh <- f
					}
				}
			},
		)
		defer srv.Close()

		sinkConn := newWSTestSinkConn(nil)
		sk := &sink{conn: sinkConn}
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()

		cli := newWSClient(wsClientConfig{
			AppID:        "cli_test",
			AppSecret:    "sec_value",
			Domain:       srv.URL,
			HTTPClient:   srv.Client(),
			EventHandler: buildEventDispatcher(appCfg{AppID: "cli_test"}, sk),
			PingInterval: time.Second,
			PingGrace:    200 * time.Millisecond,
		})
		runDone := make(chan wsSessionResult, 1)
		go func() { runDone <- cli.Run(ctx) }()

		acks := make(map[string]larkws.Frame)
		for len(acks) < 2 {
			select {
			case f := <-ackCh:
				msgID := larkws.Headers(f.Headers).GetString(larkws.HeaderMessageID)
				acks[msgID] = f
			case <-ctx.Done():
				t.Fatalf("timed out waiting for ACKs, got %d", len(acks))
			}
		}
		cancel()
		<-runDone

		// Verify fragmented text message ACK.
		fragAck := acks["msg_split_1"]
		fragHeaders := larkws.Headers(fragAck.Headers)
		if rt := fragHeaders.GetString(larkws.HeaderBizRt); rt == "" {
			t.Fatal("missing HeaderBizRt on fragmented message ACK")
		} else if _, err := strconv.ParseInt(rt, 10, 64); err != nil {
			t.Fatalf("invalid HeaderBizRt %q: %v", rt, err)
		}
		var fragResp larkws.Response
		if err := json.Unmarshal(fragAck.Payload, &fragResp); err != nil {
			t.Fatalf("unmarshal frag ack: %v", err)
		}
		if fragResp.StatusCode != http.StatusOK {
			t.Fatalf("want status 200 for fragmented event, got %d", fragResp.StatusCode)
		}

		// Verify card callback ACK carries response data.
		cardAck := acks["msg_card_1"]
		if larkws.Headers(cardAck.Headers).GetString(larkws.HeaderBizRt) == "" {
			t.Fatal("missing HeaderBizRt on card ACK")
		}
		var cardResp larkws.Response
		if err := json.Unmarshal(cardAck.Payload, &cardResp); err != nil {
			t.Fatalf("unmarshal card ack: %v", err)
		}
		if cardResp.StatusCode != http.StatusOK || !strings.Contains(string(cardResp.Data), "toast") {
			t.Fatalf("expected 200 card ACK with toast data, got code=%d data=%q", cardResp.StatusCode, string(cardResp.Data))
		}

		// Verify sink received the exact reassembled text message once.
		var msgCount int
		for _, ev := range sinkConn.events() {
			if ev.Type == "message" {
				msgCount++
				if ev.Text != "fragmented hello world payload" {
					t.Fatalf("unexpected reassembled text: %q", ev.Text)
				}
			}
		}
		if msgCount != 1 {
			t.Fatalf("expected exactly 1 reassembled message event, got %d", msgCount)
		}
	})

	t.Run("handler_error_returns_500_ack_with_biz_rt", func(t *testing.T) {
		ackCh := make(chan larkws.Frame, 2)
		srv := newMockWSServer(t,
			func(w http.ResponseWriter, r *http.Request, wsBase string) {
				_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
					Code: larkws.OK,
					Data: &larkws.Endpoint{Url: wsBase + "/ws?device_id=dev_500&service_id=7"},
				})
			},
			func(connNum int, conn *websocket.Conn, r *http.Request) {
				df, _ := makeDataFrameBytes("msg_err_1", 1, 0, makeTextMessagePayload(t, "ev_err", "om_err", "fail me"))
				_ = conn.WriteMessage(websocket.BinaryMessage, df)
				for {
					mt, msg, err := conn.ReadMessage()
					if err != nil {
						return
					}
					if mt != websocket.BinaryMessage {
						continue
					}
					var f larkws.Frame
					if f.Unmarshal(msg) == nil && larkws.FrameType(f.Method) == larkws.FrameTypeData {
						ackCh <- f
					}
				}
			},
		)
		defer srv.Close()

		// Failing sink forces eventHandler.Do to return an error.
		failingConn := newWSTestSinkConn(errors.New("events.sock unavailable"))
		sk := &sink{conn: failingConn, onFatal: func(error) {}}

		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()

		cli := newWSClient(wsClientConfig{
			AppID:        "cli_test",
			AppSecret:    "sec_value",
			Domain:       srv.URL,
			HTTPClient:   srv.Client(),
			EventHandler: buildEventDispatcher(appCfg{AppID: "cli_test"}, sk),
			PingInterval: time.Second,
			PingGrace:    200 * time.Millisecond,
		})
		runDone := make(chan wsSessionResult, 1)
		go func() { runDone <- cli.Run(ctx) }()

		select {
		case ack := <-ackCh:
			if larkws.Headers(ack.Headers).GetString(larkws.HeaderBizRt) == "" {
				t.Fatal("missing HeaderBizRt on 500 ACK")
			}
			var resp larkws.Response
			if err := json.Unmarshal(ack.Payload, &resp); err != nil {
				t.Fatalf("unmarshal 500 ack: %v", err)
			}
			if resp.StatusCode != http.StatusInternalServerError {
				t.Fatalf("want status 500, got %d", resp.StatusCode)
			}
		case <-ctx.Done():
			t.Fatal("timed out waiting for 500 ACK")
		}
		cancel()
		<-runDone
	})

	t.Run("fragment_assembler_ttl_and_bounds", func(t *testing.T) {
		a := newFragmentAssembler(5*time.Second, 8, 2)
		t0 := time.Now()

		// Invalid inputs are safely rejected.
		if _, ok := a.add(t0, "", 2, 0, []byte("a")); ok {
			t.Fatal("empty msgID should be rejected")
		}
		if _, ok := a.add(t0, "m1", 1, 0, []byte("a")); ok {
			t.Fatal("sum <= 1 should be rejected")
		}
		if _, ok := a.add(t0, "m1", 2, -1, []byte("a")); ok {
			t.Fatal("negative seq should be rejected")
		}
		if _, ok := a.add(t0, "m1", 2, 2, []byte("a")); ok {
			t.Fatal("seq >= sum should be rejected")
		}
		if _, ok := a.add(t0, "m1", 9, 0, []byte("a")); ok {
			t.Fatal("sum > maxSum should be rejected")
		}

		// Stale partial fragment expires lazily on later add.
		if _, ok := a.add(t0, "stale", 2, 0, []byte("old")); ok {
			t.Fatal("incomplete fragment should not complete")
		}
		if _, ok := a.add(t0.Add(6*time.Second), "stale", 2, 1, []byte("new")); ok {
			t.Fatal("expired prior fragment should have been evicted")
		}

		// Empty chunks still count as received fragments.
		if _, ok := a.add(t0.Add(7*time.Second), "empty_ok", 2, 0, []byte{}); ok {
			t.Fatal("should wait for second fragment")
		}
		got, ok := a.add(t0.Add(7*time.Second), "empty_ok", 2, 1, []byte("tail"))
		if !ok || string(got) != "tail" {
			t.Fatalf("expected reassembled %q, got ok=%v data=%q", "tail", ok, string(got))
		}
	})
}

// 8. Bootstrap 与 WS 握手错误语义及超时。
func TestWSClientBootstrapAndHandshakeErrorSemantics(t *testing.T) {
	t.Run("empty_app_secret_returns_client_error", func(t *testing.T) {
		cli := newWSClient(wsClientConfig{AppID: "cli_test", AppSecret: ""})
		res := cli.Run(context.Background())
		var ce *larkws.ClientError
		if !errors.As(res.Err, &ce) {
			t.Fatalf("expected *larkws.ClientError, got %T (%v)", res.Err, res.Err)
		}
	})

	t.Run("bootstrap_error_codes", func(t *testing.T) {
		cases := []struct {
			name       string
			httpStatus int
			resp       larkws.EndpointResp
			wantClient bool
		}{
			{"http_503", http.StatusServiceUnavailable, larkws.EndpointResp{Msg: "busy"}, false},
			{"system_busy", http.StatusOK, larkws.EndpointResp{Code: larkws.SystemBusy, Msg: "busy"}, false},
			{"internal_error", http.StatusOK, larkws.EndpointResp{Code: larkws.InternalError, Msg: "internal"}, false},
			{"invalid_creds", http.StatusOK, larkws.EndpointResp{Code: 10003, Msg: "invalid app"}, true},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					w.WriteHeader(tc.httpStatus)
					_ = json.NewEncoder(w).Encode(tc.resp)
				}))
				defer srv.Close()

				cli := newWSClient(wsClientConfig{
					AppID:      "cli_test",
					AppSecret:  "sec_value",
					Domain:     srv.URL,
					HTTPClient: srv.Client(),
				})
				res := cli.Run(context.Background())
				if res.Connected || res.Reason != wsReasonConnectFailed {
					t.Fatalf("expected connect_failed, got %+v", res)
				}
				if tc.wantClient {
					var ce *larkws.ClientError
					if !errors.As(res.Err, &ce) {
						t.Fatalf("expected *larkws.ClientError, got %T (%v)", res.Err, res.Err)
					}
				} else {
					var se *larkws.ServerError
					if !errors.As(res.Err, &se) {
						t.Fatalf("expected *larkws.ServerError, got %T (%v)", res.Err, res.Err)
					}
				}
			})
		}
	})

	t.Run("handshake_headers_error_semantics", func(t *testing.T) {
		cases := []struct {
			name       string
			status     string
			authCode   string
			msg        string
			wantClient bool
		}{
			{"exceed_conn_limit", strconv.Itoa(larkws.AuthFailed), strconv.Itoa(larkws.ExceedConnLimit), "too many conns", true},
			{"auth_failed_retryable", strconv.Itoa(larkws.AuthFailed), "0", "auth temp fail", false},
			{"forbidden", strconv.Itoa(larkws.Forbidden), "", "forbidden", true},
			{"server_default", "500", "", "server err", false},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				var srv *httptest.Server
				srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					wsBase := "ws" + strings.TrimPrefix(srv.URL, "http")
					if r.URL.Path == larkws.GenEndpointUri {
						_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
							Code: larkws.OK,
							Data: &larkws.Endpoint{Url: wsBase + "/ws?service_id=7"},
						})
						return
					}
					w.Header().Set(larkws.HeaderHandshakeStatus, tc.status)
					w.Header().Set(larkws.HeaderHandshakeMsg, tc.msg)
					if tc.authCode != "" {
						w.Header().Set(larkws.HeaderHandshakeAuthErrCode, tc.authCode)
					}
					w.WriteHeader(http.StatusUnauthorized)
				}))
				defer srv.Close()

				cli := newWSClient(wsClientConfig{
					AppID:      "cli_test",
					AppSecret:  "sec_value",
					Domain:     srv.URL,
					HTTPClient: srv.Client(),
				})
				res := cli.Run(context.Background())
				if res.Connected || res.Reason != wsReasonConnectFailed {
					t.Fatalf("expected connect_failed, got %+v", res)
				}
				if tc.wantClient {
					var ce *larkws.ClientError
					if !errors.As(res.Err, &ce) {
						t.Fatalf("expected *larkws.ClientError, got %T (%v)", res.Err, res.Err)
					}
				} else {
					var se *larkws.ServerError
					if !errors.As(res.Err, &se) {
						t.Fatalf("expected *larkws.ServerError, got %T (%v)", res.Err, res.Err)
					}
				}
			})
		}
	})

	t.Run("bootstrap_and_handshake_timeouts", func(t *testing.T) {
		unblockBootstrap := make(chan struct{})
		slowBootstrap := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			select {
			case <-unblockBootstrap:
			case <-r.Context().Done():
			}
		}))
		defer func() {
			close(unblockBootstrap)
			slowBootstrap.Close()
		}()

		start := time.Now()
		cli := newWSClient(wsClientConfig{
			AppID:            "cli_test",
			AppSecret:        "sec_value",
			Domain:           slowBootstrap.URL,
			HTTPClient:       slowBootstrap.Client(),
			BootstrapTimeout: 80 * time.Millisecond,
		})
		res := cli.Run(context.Background())
		if res.Connected || res.Reason != wsReasonConnectFailed {
			t.Fatalf("expected connect_failed on slow bootstrap, got %+v", res)
		}
		if elapsed := time.Since(start); elapsed > time.Second {
			t.Fatalf("bootstrap timeout took too long: %v", elapsed)
		}

		unblockWS := make(chan struct{})
		var slowWS *httptest.Server
		slowWS = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			wsBase := "ws" + strings.TrimPrefix(slowWS.URL, "http")
			if r.URL.Path == larkws.GenEndpointUri {
				_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
					Code: larkws.OK,
					Data: &larkws.Endpoint{Url: wsBase + "/ws?service_id=7"},
				})
				return
			}
			select {
			case <-unblockWS:
			case <-r.Context().Done():
			}
		}))
		defer func() {
			close(unblockWS)
			slowWS.Close()
		}()

		start = time.Now()
		cli2 := newWSClient(wsClientConfig{
			AppID:            "cli_test",
			AppSecret:        "sec_value",
			Domain:           slowWS.URL,
			HTTPClient:       slowWS.Client(),
			HandshakeTimeout: 80 * time.Millisecond,
		})
		res2 := cli2.Run(context.Background())
		if res2.Connected || res2.Reason != wsReasonConnectFailed {
			t.Fatalf("expected connect_failed on slow handshake, got %+v", res2)
		}
		if elapsed := time.Since(start); elapsed > time.Second {
			t.Fatalf("handshake timeout took too long: %v", elapsed)
		}
	})
}

type readDeadlineRecord struct {
	delta time.Duration
}

type recordingReadDeadlineConn struct {
	net.Conn
	armed    atomic.Bool
	mu       sync.Mutex
	records  []readDeadlineRecord
	shortCh  chan struct{}
	shortHit sync.Once
}

func (c *recordingReadDeadlineConn) SetReadDeadline(t time.Time) error {
	if c.armed.Load() && !t.IsZero() {
		delta := time.Until(t)
		c.mu.Lock()
		c.records = append(c.records, readDeadlineRecord{delta: delta})
		c.mu.Unlock()
		if delta >= time.Second && delta <= 3*time.Second {
			c.shortHit.Do(func() { close(c.shortCh) })
		}
	}
	return c.Conn.SetReadDeadline(t)
}

func (c *recordingReadDeadlineConn) snapshot() []readDeadlineRecord {
	c.mu.Lock()
	defer c.mu.Unlock()
	out := make([]readDeadlineRecord, len(c.records))
	copy(out, c.records)
	return out
}

// 9. 底层 net.Conn 的 SetReadDeadline 随建连与 Pong 动态心跳周期实时刷新。
func TestWSClientRefreshesReadDeadlineOnConnectAndDynamicPong(t *testing.T) {
	srv := newMockWSServer(t,
		func(w http.ResponseWriter, r *http.Request, wsBase string) {
			_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
				Code: larkws.OK,
				Data: &larkws.Endpoint{
					Url:          wsBase + "/ws?device_id=dev_rd&service_id=7",
					ClientConfig: &larkws.ClientConfig{PingInterval: 10},
				},
			})
		},
		func(connNum int, conn *websocket.Conn, r *http.Request) {
			for {
				mt, msg, err := conn.ReadMessage()
				if err != nil {
					return
				}
				if mt != websocket.BinaryMessage {
					continue
				}
				var f larkws.Frame
				if err := f.Unmarshal(msg); err != nil {
					continue
				}
				hs := larkws.Headers(f.Headers)
				if larkws.FrameType(f.Method) == larkws.FrameTypeControl &&
					larkws.MessageType(hs.GetString(larkws.HeaderType)) == larkws.MessageTypePing {
					pong, _ := makePongFrameBytes(f.Service, &larkws.ClientConfig{PingInterval: 1})
					_ = conn.WriteMessage(websocket.BinaryMessage, pong)
				}
			}
		},
	)
	defer srv.Close()

	var recConn *recordingReadDeadlineConn
	var recMu sync.Mutex

	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()

	cli := newWSClient(wsClientConfig{
		AppID:        "cli_test",
		AppSecret:    "sec_value",
		Domain:       srv.URL,
		HTTPClient:   srv.Client(),
		PingInterval: 2 * time.Minute,
		PingGrace:    100 * time.Millisecond,
		WriteTimeout: 500 * time.Millisecond,
		NetDialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
			raw, err := (&net.Dialer{}).DialContext(ctx, network, addr)
			if err != nil {
				return nil, err
			}
			rc := &recordingReadDeadlineConn{
				Conn:    raw,
				shortCh: make(chan struct{}),
			}
			recMu.Lock()
			recConn = rc
			recMu.Unlock()
			return rc, nil
		},
		OnConnected: func() {
			recMu.Lock()
			if recConn != nil {
				recConn.armed.Store(true)
			}
			recMu.Unlock()
		},
	})

	runDone := make(chan wsSessionResult, 1)
	go func() { runDone <- cli.Run(ctx) }()

	deadline := time.After(2 * time.Second)
	for {
		recMu.Lock()
		rc := recConn
		recMu.Unlock()
		if rc != nil {
			select {
			case <-rc.shortCh:
				goto observed
			case <-deadline:
				t.Fatalf("timed out waiting for refreshed short SetReadDeadline; records=%+v", rc.snapshot())
			}
		}
		select {
		case <-deadline:
			t.Fatal("timed out waiting for dial")
		case <-time.After(5 * time.Millisecond):
		}
	}

observed:
	cancel()
	<-runDone

	recMu.Lock()
	records := recConn.snapshot()
	recMu.Unlock()

	var sawInitialLong, sawRefreshedShort bool
	for _, r := range records {
		if r.delta >= 18*time.Second && r.delta <= 22*time.Second {
			sawInitialLong = true
		}
		if r.delta >= 1500*time.Millisecond && r.delta <= 3*time.Second {
			sawRefreshedShort = true
		}
	}
	if !sawInitialLong || !sawRefreshedShort {
		t.Fatalf("expected both initial (~20.1s) and refreshed (~2.1s) SetReadDeadline calls, got %+v", records)
	}
}

// 10. 事件回调 panic 时日志对包含 URL 凭据的 panic 内容脱敏。
func TestWSClientHandlerPanicSanitizesURLSecrets(t *testing.T) {
	const panicSecretCanary = "tk_panic_secret_5544"

	srv := newMockWSServer(t,
		func(w http.ResponseWriter, r *http.Request, wsBase string) {
			_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
				Code: larkws.OK,
				Data: &larkws.Endpoint{Url: wsBase + "/ws?device_id=dev_p&service_id=7"},
			})
		},
		func(connNum int, conn *websocket.Conn, r *http.Request) {
			df, _ := makeDataFrameBytes("m_panic", 1, 0, makeTextMessagePayload(t, "ev_panic", "om_panic", "trigger"))
			_ = conn.WriteMessage(websocket.BinaryMessage, df)
			for {
				if _, _, err := conn.ReadMessage(); err != nil {
					return
				}
			}
		},
	)
	defer srv.Close()

	panicked := make(chan struct{})
	var once sync.Once
	handler := dispatcher.NewEventDispatcher("", "").
		OnP2MessageReceiveV1(func(ctx context.Context, e *larkim.P2MessageReceiveV1) error {
			once.Do(func() { close(panicked) })
			panic("boom on wss://frontier.example.test/ws/v2?access_key=ak_panic&ticket=" + panicSecretCanary)
		})

	logs := &syncBuffer{}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()

	cli := newWSClient(wsClientConfig{
		AppID:        "cli_test",
		AppSecret:    "sec_value",
		Domain:       srv.URL,
		HTTPClient:   srv.Client(),
		EventHandler: handler,
		PingInterval: time.Second,
		PingGrace:    200 * time.Millisecond,
		LogOutput:    logs,
	})
	runDone := make(chan wsSessionResult, 1)
	go func() { runDone <- cli.Run(ctx) }()

	select {
	case <-panicked:
	case <-ctx.Done():
		t.Fatal("timed out waiting for panicking event handler")
	}

	// Cancel session and wait for Run() to drain the panicking handler's deferred recover() log.
	cancel()
	<-runDone

	logText := logs.String()
	if !strings.Contains(logText, "websocket event handler panic app=cli_test:") {
		t.Fatalf("expected sanitized panic log, got:\n%s", logText)
	}
	if strings.Contains(logText, panicSecretCanary) || strings.Contains(logText, "ak_panic") {
		t.Fatalf("panic URL secret leaked into logs:\n%s", logText)
	}
	if !strings.Contains(logText, "wss://frontier.example.test/ws/v2") {
		t.Fatalf("expected redacted base URL in panic log, got:\n%s", logText)
	}
}

// 11. 外部事件回调阻塞且无视 ctx 时，Close() 与 Run() 在有界 drain 窗口内返回不死锁。
func TestWSClientBlockedEventHandlerDoesNotStallSessionExit(t *testing.T) {
	srv := newMockWSServer(t,
		func(w http.ResponseWriter, r *http.Request, wsBase string) {
			_ = json.NewEncoder(w).Encode(&larkws.EndpointResp{
				Code: larkws.OK,
				Data: &larkws.Endpoint{Url: wsBase + "/ws?device_id=dev_hang&service_id=7"},
			})
		},
		func(connNum int, conn *websocket.Conn, r *http.Request) {
			df, _ := makeDataFrameBytes("m_hang", 1, 0, makeTextMessagePayload(t, "ev_hang", "om_hang", "block handler"))
			_ = conn.WriteMessage(websocket.BinaryMessage, df)
			for {
				if _, _, err := conn.ReadMessage(); err != nil {
					return
				}
			}
		},
	)
	defer srv.Close()

	handlerEntered := make(chan struct{})
	unblockHandler := make(chan struct{})
	handlerExited := make(chan struct{})
	var enterOnce sync.Once
	var unblockOnce sync.Once
	releaseHandler := func() {
		unblockOnce.Do(func() { close(unblockHandler) })
	}
	defer func() {
		releaseHandler()
		select {
		case <-handlerExited:
		case <-time.After(time.Second):
		}
	}()

	handler := dispatcher.NewEventDispatcher("", "").
		OnP2MessageReceiveV1(func(ctx context.Context, e *larkim.P2MessageReceiveV1) error {
			enterOnce.Do(func() { close(handlerEntered) })
			defer close(handlerExited)
			// Intentionally ignore ctx to simulate a stalled downstream sink write.
			<-unblockHandler
			return nil
		})

	cli := newWSClient(wsClientConfig{
		AppID:               "cli_test",
		AppSecret:           "sec_value",
		Domain:              srv.URL,
		HTTPClient:          srv.Client(),
		EventHandler:        handler,
		PingInterval:        time.Second,
		PingGrace:           200 * time.Millisecond,
		WriteTimeout:        500 * time.Millisecond,
		HandlerDrainTimeout: 60 * time.Millisecond,
	})

	runDone := make(chan wsSessionResult, 1)
	go func() { runDone <- cli.Run(context.Background()) }()

	select {
	case <-handlerEntered:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for event handler to start")
	}

	startClose := time.Now()
	cli.Close()

	select {
	case res := <-runDone:
		elapsed := time.Since(startClose)
		if !res.Connected || res.Reason != wsReasonClosed {
			t.Fatalf("unexpected session result: %+v", res)
		}
		if elapsed > 500*time.Millisecond {
			t.Fatalf("Run() stalled behind blocked event handler: elapsed=%v", elapsed)
		}
	case <-time.After(time.Second):
		t.Fatal("Run() deadlocked waiting on blocked event handler")
	}

	// Unblock handler and wait for clean exit before finishing test.
	releaseHandler()
	select {
	case <-handlerExited:
	case <-time.After(time.Second):
		t.Fatal("blocked event handler did not exit after release")
	}
}
