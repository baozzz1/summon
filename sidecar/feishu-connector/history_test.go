package main

import (
	"context"
	"encoding/json"
	"fmt"
	"github.com/gorilla/websocket"
	larkws "github.com/larksuite/oapi-sdk-go/v3/ws"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func historyFixture(t *testing.T, serve http.HandlerFunc) (*historyRecovery, *recordingConn) {
	t.Helper()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/open-apis/auth/v3/tenant_access_token/internal" {
			fmt.Fprint(w, `{"code":0,"tenant_access_token":"fixture","expire":7200}`)
			return
		}
		if r.Header.Get("Authorization") != "Bearer fixture" {
			t.Error("missing tenant authorization")
		}
		serve(w, r)
	}))
	t.Cleanup(srv.Close)
	c := &recordingConn{}
	h := newHistoryRecovery(appCfg{AppID: "cli_test"}, &sink{conn: c}, srv.URL, srv.Client(), io.Discard)
	h.started = time.UnixMilli(1000)
	h.observe(outEvent{ChatID: "oc_g", ChatType: "group", Sender: "ou_user", SenderType: "user", SenderUnionID: "on_user"})
	return h, c
}

func historyRow(id string, ms int, deleted bool) string {
	return fmt.Sprintf(`{"chat_id":"oc_g","message_id":%q,"create_time":"%d","deleted":%t,"sender":{"id":"ou_user","id_type":"open_id","sender_type":"user"},"parent_id":"om_parent","root_id":"om_root","thread_id":"omt_thread","msg_type":"text","body":{"content":"{\"text\":\"@_user_1 edited\"}"},"mentions":[{"id":"ou_bot","name":"Bot","key":"@_user_1"}]}`, id, ms, deleted)
}

func historyEvents(t *testing.T, c *recordingConn) []outEvent {
	t.Helper()
	c.mu.Lock()
	defer c.mu.Unlock()
	events := make([]outEvent, len(c.writes))
	for i, b := range c.writes {
		if err := json.Unmarshal(b, &events[i]); err != nil {
			t.Fatal(err)
		}
	}
	return events
}

func waitHistory(t *testing.T, h *historyRecovery) {
	t.Helper()
	h.mu.Lock()
	var scans []*recoveryScan
	for _, s := range h.scans {
		scans = append(scans, s)
	}
	h.mu.Unlock()
	for _, s := range scans {
		select {
		case <-s.done:
		case <-time.After(3 * time.Second):
			t.Fatal("scan stalled")
		}
	}
}

func TestHistoryRetryDuringPagination(t *testing.T) {
	entered, release := make(chan struct{}), make(chan struct{})
	h, c := historyFixture(t, func(w http.ResponseWriter, r *http.Request) {
		q := r.URL.Query()
		if r.URL.Path != "/open-apis/im/v1/messages" || q.Get("container_id") != "oc_g" || q.Get("start_time") != "2" || q.Get("end_time") != "6" || q.Get("sort_type") != "ByCreateTimeAsc" {
			t.Error("wrong history request")
		}
		if q.Get("page_token") == "" {
			fmt.Fprintf(w, `{"code":0,"data":{"items":[%s,%s],"has_more":true,"page_token":"next"}}`, historyRow("om_text", 3100, false), historyRow("om_removed", 3500, false))
			return
		}
		close(entered)
		<-release
		fmt.Fprintf(w, `{"code":0,"data":{"items":[%s,%s,%s,%s]}}`, historyRow("om_removed", 3500, true), historyRow("om_early", 2100, false), historyRow("om_text", 3100, false), historyRow("om_late", 5100, false))
	})
	h.reconnect(t.Context(), time.UnixMilli(2000), time.UnixMilli(5000))
	select {
	case <-entered:
	case <-time.After(2 * time.Second):
		close(release)
		t.Fatal("no page 2")
	}
	dispatcher := h.dispatcher(h.app, h.sink, defaultMergeForwardService, defaultMergeForwardSlots, defaultMergeForwardSpoolStore)
	payload := strings.ReplaceAll(string(textEventPayload()), "1710000000000", "3100")
	var wg sync.WaitGroup
	for i := 0; i < 24; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			body := payload
			if i%2 == 0 {
				body = strings.ReplaceAll(payload, "om_text", "om_removed")
			}
			if _, err := dispatcher.Do(t.Context(), []byte(body)); err != nil {
				t.Error(err)
			}
		}()
	}
	// A cancelled retry must not be ACKed or race ahead of the history response.
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if err := h.live(ctx, outEvent{Type: "message", ChatID: "oc_g", MessageID: "om_removed", CreateTimeMs: 3500}); err == nil {
		t.Error("retry bypassed history barrier")
	}
	close(release)
	wg.Wait()
	waitHistory(t, h)
	events := historyEvents(t, c)
	if len(events) != 3 || events[0].Type != "message_recalled" || events[0].MessageID != "om_removed" || events[1].MessageID != "om_early" || events[2].MessageID != "om_text" {
		t.Fatalf("unexpected delivery: %+v", events)
	}
	e := events[2]
	if e.AppID != "cli_test" || e.ChatType != "group" || e.SenderUnionID != "on_user" || e.Text != "@_user_1 edited" || len(e.Mentions) != 1 || e.Mentions[0].OpenID != "ou_bot" || e.ParentID != "om_parent" || e.ThreadID != "omt_thread" || e.RootID != "om_root" {
		t.Fatalf("metadata lost: %+v", e)
	}
}

func TestHistoryPermissionFallback(t *testing.T) {
	for _, code := range []int{230027, 99991672, 403, 500} {
		t.Run(fmt.Sprint(code), func(t *testing.T) {
			h, c := historyFixture(t, func(w http.ResponseWriter, r *http.Request) {
				if code < 600 {
					w.WriteHeader(code)
				}
				fmt.Fprintf(w, `{"code":%d,"msg":"private diagnostic"}`, code)
			})
			var log strings.Builder
			h.log = &log
			h.reconnect(t.Context(), time.UnixMilli(2000), time.UnixMilli(5000))
			e := outEvent{Type: "message", ChatID: "oc_g", ChatType: "group", MessageID: "om_retry", CreateTimeMs: 3100}
			if err := h.live(t.Context(), e); err != nil {
				t.Fatal(err)
			}
			waitHistory(t, h)
			if c.writeCount() != 1 || !strings.Contains(log.String(), "fallback=websocket") || strings.Contains(log.String(), "private") || (code != 500 && !strings.Contains(log.String(), "permission_denied")) {
				t.Fatalf("fallback failed: %s", log.String())
			}
		})
	}
}

func TestHistoryLiveFirstAndRecall(t *testing.T) {
	h, c := historyFixture(t, func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprintf(w, `{"code":0,"data":{"items":[%s,%s]}}`, historyRow("om_live", 3200, false), historyRow("om_deleted", 3300, false))
	})
	e := outEvent{Type: "message", ChatID: "oc_g", ChatType: "group", MessageID: "om_live", CreateTimeMs: 3200}
	if err := h.live(t.Context(), e); err != nil {
		t.Fatal(err)
	}
	if err := h.emit(outEvent{Type: "message_recalled", ChatID: "oc_g", MessageID: "om_deleted"}); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		h.reconnect(t.Context(), time.UnixMilli(2000), time.UnixMilli(5000))
	}
	waitHistory(t, h)
	if c.writeCount() != 2 {
		t.Fatalf("replayed live or recalled message: %+v", historyEvents(t, c))
	}
}

func TestHistoryIdentityAndChatBoundary(t *testing.T) {
	row := historyRow("om_valid", 3000, false)
	for _, bad := range []string{strings.ReplaceAll(row, "oc_g", "oc_other"), strings.ReplaceAll(row, "open_id", "app_id"), strings.ReplaceAll(row, `"user"`, `"app"`), strings.ReplaceAll(row, `"deleted":false,`, ""), strings.ReplaceAll(row, "3000", "1000")} {
		var m historyItem
		if err := json.Unmarshal([]byte(bad), &m); err != nil {
			t.Fatal(err)
		}
		if _, ok := m.event("cli_test", activeChat{id: "oc_g", kind: "p2p"}, &recoveryScan{from: 2000, through: 5000}); ok {
			t.Fatal("unsafe history item admitted")
		}
	}
	h, c := historyFixture(t, func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/open-apis/contact/") {
			fmt.Fprint(w, `{"code":0,"data":{"user":{"open_id":"ou_other","union_id":"on_other"}}}`)
			return
		}
		fmt.Fprintf(w, `{"code":0,"data":{"items":[%s]}}`, strings.ReplaceAll(row, "ou_user", "ou_unknown"))
	})
	h.reconnect(t.Context(), time.UnixMilli(2000), time.UnixMilli(5000))
	waitHistory(t, h)
	if c.writeCount() != 0 {
		t.Fatal("mismatched identity consumed retry")
	}
}

func TestHistoryGapAndWriteFailure(t *testing.T) {
	now := time.Now()
	for _, tc := range []struct {
		res wsSessionResult
		age time.Duration
	}{
		{wsSessionResult{ConnectedFor: time.Hour, HasPong: true, LastPongAge: 100 * time.Second}, 115 * time.Second},
		{wsSessionResult{ConnectedFor: 30 * time.Second}, 45 * time.Second},
	} {
		if now.Sub(gapStart(now, tc.res)) != tc.age {
			t.Fatal("gap must include silent disconnect")
		}
	}
	h := newHistoryRecovery(appCfg{}, &sink{}, "", nil, io.Discard)
	e := outEvent{Type: "message", MessageID: "om_write"}
	if h.emit(e) == nil {
		t.Fatal("disconnected socket")
	}
	c := &recordingConn{}
	h.sink.conn = c
	if err := h.emit(e); err != nil || c.writeCount() != 1 {
		t.Fatal("failed write consumed id")
	}
}

// Exercise the actual reconnect hook with a socket that closes after ACK.
// The second connection sends nothing: only history can recover the gap.
func TestHistorySocketReconnect(t *testing.T) {
	var gap atomic.Int64
	first := makeTextMessagePayload(t, "ev_seed", "om_seed", "seed")
	frame, err := makeDataFrameBytes("m_seed", 1, 0, first)
	if err != nil {
		t.Fatal(err)
	}
	server := newMockWSServer(t, func(w http.ResponseWriter, r *http.Request, base string) {
		json.NewEncoder(w).Encode(&larkws.EndpointResp{Code: larkws.OK, Data: &larkws.Endpoint{Url: base + "/ws?device_id=dev_1&service_id=7"}})
	}, func(n int, c *websocket.Conn, r *http.Request) {
		if n == 1 {
			if err := c.WriteMessage(websocket.BinaryMessage, frame); err != nil {
				return
			}
		}
		for {
			_, b, err := c.ReadMessage()
			if err != nil {
				return
			}
			var f larkws.Frame
			if f.Unmarshal(b) == nil && n == 1 && larkws.FrameType(f.Method) == larkws.FrameTypeData {
				gap.Store(time.Now().UnixMilli())
				return
			}
		}
	})
	defer server.Close()
	api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case larkws.GenEndpointUri:
			http.Redirect(w, r, server.URL+r.URL.Path, http.StatusTemporaryRedirect)
		case "/open-apis/auth/v3/tenant_access_token/internal":
			fmt.Fprint(w, `{"code":0,"tenant_access_token":"fixture"}`)
		case "/open-apis/im/v1/messages":
			if gap.Load() == 0 || r.URL.Query().Get("container_id") != "oc_test_chat" {
				t.Error("invalid reconnect query")
			}
			row := strings.NewReplacer("oc_g", "oc_test_chat", "ou_user", "ou_test_sender").Replace(historyRow("om_gap", int(gap.Load()), false))
			fmt.Fprintf(w, `{"code":0,"data":{"items":[%s]}}`, row)
		default:
			t.Error("unexpected API path")
			http.NotFound(w, r)
		}
	}))
	defer api.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
	conn := newWSTestSinkConn(nil)
	done := make(chan struct{})
	go func() {
		defer close(done)
		runAppLoop(ctx, appCfg{AppID: "cli_test", AppSecret: "fixture"}, &sink{conn: conn}, appRunOptions{Domain: api.URL, HTTPClient: api.Client(), BackoffMin: 10 * time.Millisecond, LogOutput: io.Discard})
	}()
	defer func() { cancel(); <-done }()
	for _, id := range []string{"om_seed", "om_gap"} {
		select {
		case e := <-conn.notify:
			if e.MessageID != id || e.ChatType != "p2p" || e.SenderUnionID != "on_test_sender" {
				t.Fatalf("bad event: %+v", e)
			}
		case <-ctx.Done():
			t.Fatalf("missing %s", id)
		}
	}
}

func TestHistoryLatestVersionAndNestedMessages(t *testing.T) {
	for _, reverse := range []bool{false, true} {
		t.Run(fmt.Sprint(reverse), func(t *testing.T) {
			row := historyRow("om_version", 2500, false)
			old := strings.Replace(row, "edited", "obsolete", 1)
			latest := strings.Replace(row, "{", `{"updated":true,"update_time":"4010",`, 1)
			if reverse {
				old, latest = latest, old
			}
			nested := func(id string, deleted bool) string {
				return strings.Replace(historyRow(id, 2400, deleted), "{", `{"upper_message_id":"om_bundle",`, 1)
			}
			h, c := historyFixture(t, func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Query().Get("page_token") == "" {
					fmt.Fprintf(w, `{"code":0,"data":{"items":[%s,%s],"has_more":true,"page_token":"next"}}`, old, nested("om_child", false))
				} else {
					fmt.Fprintf(w, `{"code":0,"data":{"items":[%s,%s]}}`, latest, nested("om_child_deleted", true))
				}
			})
			h.reconnect(t.Context(), time.UnixMilli(2000), time.UnixMilli(5000))
			waitHistory(t, h)
			events := historyEvents(t, c)
			if len(events) != 1 || events[0].MessageID != "om_version" || events[0].Text != "@_user_1 edited" {
				t.Fatalf("expected only the latest top-level body: %+v", events)
			}
		})
	}
}
