package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
)

// One instance per app, shared by successive sockets. Keep only identifiers,
// never historical message bodies, outside the lifetime of a scan.
const (
	historyWindow = 10 * time.Minute // daemon's inbound age limit
	recentChats   = 32
	historyPages  = 10
)

type activeChat struct {
	id, kind string
	at       time.Time
}
type recoveryScan struct {
	from, through int64
	done          chan struct{}
}
type historyRecovery struct {
	app     appCfg
	sink    *sink
	base    string
	client  *http.Client
	tokens  *tenantTokenCache
	log     io.Writer
	started time.Time

	mu     sync.Mutex
	chats  []activeChat
	unions map[string]string
	scans  map[string]*recoveryScan

	deliveryMu sync.Mutex
	delivered  map[string]time.Time
	recalled   map[string]time.Time
	nextSweep  time.Time
}

func newHistoryRecovery(app appCfg, sk *sink, base string, client *http.Client, log io.Writer) *historyRecovery {
	if client == nil {
		client = defaultFeishuHTTPClient
	}
	return &historyRecovery{app: app, sink: sk, base: base, client: client, tokens: newTenantTokenCache(), log: log, started: time.Now(),
		unions: make(map[string]string), scans: make(map[string]*recoveryScan), delivered: make(map[string]time.Time), recalled: make(map[string]time.Time)}
}

func (h *historyRecovery) observe(e outEvent) {
	if e.ChatID == "" || (e.ChatType != "p2p" && e.ChatType != "group" && e.ChatType != "topic_group") {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	if e.SenderType == "user" && e.Sender != "" && e.SenderUnionID != "" {
		if len(h.unions) >= 4096 {
			clear(h.unions)
		}
		h.unions[e.Sender] = e.SenderUnionID
	}
	for i, c := range h.chats {
		if c.id == e.ChatID {
			h.chats = append(h.chats[:i], h.chats[i+1:]...)
			break
		}
	}
	h.chats = append(h.chats, activeChat{e.ChatID, e.ChatType, time.Now()})
	if len(h.chats) > recentChats {
		h.chats = h.chats[1:]
	}
}

// Serialize both producers through the socket write. Failed writes must not
// consume an ID. A recall is independent of a previous successful delivery.
func (h *historyRecovery) emit(e outEvent) error {
	h.deliveryMu.Lock()
	defer h.deliveryMu.Unlock()
	now := time.Now()
	if !now.Before(h.nextSweep) {
		for _, m := range []map[string]time.Time{h.delivered, h.recalled} {
			for id, t := range m {
				if now.Sub(t) > historyWindow {
					delete(m, id)
				}
			}
		}
		h.nextSweep = now.Add(time.Minute)
	}
	if e.MessageID == "" {
		return h.sink.write(e)
	}
	if _, ok := h.recalled[e.MessageID]; ok {
		return nil
	}
	m := h.delivered
	if e.Type == "message_recalled" {
		m = h.recalled
	} else if _, ok := m[e.MessageID]; ok {
		return nil
	}
	if err := h.sink.write(e); err != nil {
		return err
	}
	m[e.MessageID] = now
	return nil
}

// A concurrent retry can carry the pre-edit body or precede its recall.
// Let the history snapshot win. Never acknowledge a retry on a wait timeout.
func (h *historyRecovery) live(ctx context.Context, e outEvent) error {
	h.observe(e)
	h.mu.Lock()
	scan := h.scans[e.ChatID]
	h.mu.Unlock()
	if scan != nil && (e.CreateTimeMs == 0 || (e.CreateTimeMs >= scan.from && e.CreateTimeMs <= scan.through)) {
		select {
		case <-scan.done:
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(2 * time.Second):
			return errors.New("history lookup pending")
		}
	}
	return h.emit(e)
}

func gapStart(now time.Time, res wsSessionResult) time.Time {
	age := res.ConnectedFor
	if res.HasPong {
		age = res.LastPongAge
	}
	return now.Add(-age - 15*time.Second)
}

// Called before the new socket starts reading. Each chat has its own barrier,
// so a slow group cannot stall unrelated live messages.
func (h *historyRecovery) reconnect(ctx context.Context, from, now time.Time) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if from.Before(h.started) {
		from = h.started
	}
	if from.Before(now.Add(-historyWindow)) {
		from = now.Add(-historyWindow)
	}
	batch, cancel := context.WithTimeout(ctx, 9*time.Second)
	var wg sync.WaitGroup
	slots := make(chan struct{}, 4)
	for i := len(h.chats) - 1; i >= 0; i-- {
		chat := h.chats[i]
		if now.Sub(chat.at) > 24*time.Hour {
			continue
		}
		scan := &recoveryScan{from: from.UnixMilli(), through: now.UnixMilli(), done: make(chan struct{})}
		prev := h.scans[chat.id]
		if prev != nil {
			scan.from = max(now.Add(-historyWindow).UnixMilli(), min(scan.from, prev.from))
		}
		h.scans[chat.id] = scan
		wg.Add(1)
		go func() {
			defer wg.Done()
			defer func() {
				h.mu.Lock()
				if h.scans[chat.id] == scan {
					delete(h.scans, chat.id)
				}
				close(scan.done)
				h.mu.Unlock()
			}()
			if prev != nil {
				<-prev.done
			}
			select {
			case slots <- struct{}{}:
			case <-batch.Done():
				return
			}
			defer func() { <-slots }()
			lookup, cancel := context.WithTimeout(batch, 6*time.Second)
			defer cancel()
			if err := h.pull(lookup, chat, scan); err != nil && ctx.Err() == nil {
				fmt.Fprintf(h.log, "[summon-sidecar] history app=%s chat_type=%s status=%s fallback=websocket\n", h.app.AppID, chat.kind, err)
			}
		}()
	}
	go func() { wg.Wait(); cancel() }()
}

type historyItem struct {
	mergeForwardNestedMsg
	ID         string `json:"message_id"`
	Chat       string `json:"chat_id"`
	Parent     string `json:"parent_id"`
	Thread     string `json:"thread_id"`
	Root       string `json:"root_id"`
	Deleted    *bool  `json:"deleted"`
	Updated    bool   `json:"updated"`
	UpdateTime string `json:"update_time"`
}

// Overlapping pages can straddle an edit. Keep the newest body in the
// original position so equal creation timestamps stay in server order.
func (m historyItem) supersedes(old historyItem) bool {
	a, _ := strconv.ParseInt(m.UpdateTime, 10, 64)
	b, _ := strconv.ParseInt(old.UpdateTime, 10, 64)
	if m.Updated != old.Updated && (a == 0 || b == 0 || a == b) {
		return m.Updated
	}
	return a >= b
}

type historyStatus struct {
	Code *int `json:"code"`
}

func (s historyStatus) resultCode() *int { return s.Code }

type historyPage struct {
	historyStatus
	Data *struct {
		Items []historyItem `json:"items"`
		More  bool          `json:"has_more"`
		Next  string        `json:"page_token"`
	} `json:"data"`
}

var errHistory = errors.New("unavailable")
var errPermission = errors.New("permission_denied")

// Keep API bodies, bearer tokens and transport errors out of diagnostics.
func (h *historyRecovery) get(ctx context.Context, path, token string, dst interface{ resultCode() *int }) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, h.base+path, nil)
	if err != nil {
		return errHistory
	}
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := h.client.Do(req)
	if err != nil {
		return errHistory
	}
	defer resp.Body.Close()
	if resp.StatusCode == http.StatusForbidden {
		return errPermission
	}
	if json.NewDecoder(io.LimitReader(resp.Body, 8<<20)).Decode(dst) != nil {
		return errHistory
	}
	code := dst.resultCode()
	if code != nil && (*code == 99991672 || *code == 230027) {
		return errPermission
	}
	if resp.StatusCode != 200 || code == nil || *code != 0 {
		return errHistory
	}
	return nil
}

type historyContact struct {
	historyStatus
	Data struct {
		User struct {
			Open  string `json:"open_id"`
			Union string `json:"union_id"`
		} `json:"user"`
	} `json:"data"`
}

// History only supplies open_id. Preserve union-based allowlists without
// trusting display names or borrowing an identity from another app.
func (h *historyRecovery) union(ctx context.Context, token, id string) string {
	h.mu.Lock()
	union := h.unions[id]
	h.mu.Unlock()
	if union != "" {
		return union
	}
	var contact historyContact
	if h.get(ctx, "/open-apis/contact/v3/users/"+url.PathEscape(id)+"?user_id_type=open_id", token, &contact) == nil && contact.Data.User.Open == id && contact.Data.User.Union != "" {
		h.mu.Lock()
		if len(h.unions) < 4096 {
			h.unions[id] = contact.Data.User.Union
		}
		h.mu.Unlock()
		return contact.Data.User.Union
	}
	return ""
}

func (h *historyRecovery) pull(ctx context.Context, chat activeChat, scan *recoveryScan) error {
	token, err := fetchTenantAccessToken(ctx, h.client, h.tokens, h.base, h.app)
	if err != nil {
		return errHistory
	}
	q := url.Values{"container_id_type": {"chat"}, "container_id": {chat.id}, "sort_type": {"ByCreateTimeAsc"}, "page_size": {"50"},
		"start_time": {strconv.FormatInt(scan.from/1000, 10)}, "end_time": {strconv.FormatInt(scan.through/1000+1, 10)}}
	var items []historyItem
	positions := make(map[string]int)
	for page := 0; ; page++ {
		var r historyPage
		if err := h.get(ctx, "/open-apis/im/v1/messages?"+q.Encode(), token, &r); err != nil {
			return err
		}
		if r.Data == nil {
			return errHistory
		}
		// Install all tombstones first, including a later deleted copy on a page boundary.
		for _, m := range r.Data.Items {
			ms, err := strconv.ParseInt(m.CreateTime, 10, 64)
			// A forwarded child may quote another user's command or recall.
			if err != nil || ms < scan.from || ms > scan.through || m.Chat != chat.id || m.ID == "" || m.UpperMessageID != "" || m.Deleted == nil {
				continue
			}
			if *m.Deleted {
				if err := h.emit(outEvent{Type: "message_recalled", AppID: h.app.AppID, ChatID: chat.id, MessageID: m.ID}); err != nil {
					return errHistory
				}
				continue
			}
			if i, ok := positions[m.ID]; ok {
				if m.supersedes(items[i]) {
					items[i] = m
				}
			} else {
				positions[m.ID] = len(items)
				items = append(items, m)
			}
		}
		if !r.Data.More {
			break
		}
		if r.Data.Next == "" || page+1 >= historyPages {
			return errHistory
		}
		q.Set("page_token", r.Data.Next)
	}
	sort.SliceStable(items, func(i, j int) bool {
		a, _ := strconv.ParseInt(items[i].CreateTime, 10, 64)
		b, _ := strconv.ParseInt(items[j].CreateTime, 10, 64)
		return a < b
	})
	var incomplete bool
	for _, m := range items {
		e, ok := m.event(h.app.AppID, chat, scan)
		if !ok {
			continue
		}
		h.deliveryMu.Lock()
		_, sent := h.delivered[e.MessageID]
		_, deleted := h.recalled[e.MessageID]
		h.deliveryMu.Unlock()
		if sent || deleted {
			continue
		}
		e.SenderUnionID = h.union(ctx, token, e.Sender)
		if e.SenderUnionID == "" {
			// A retry may still provide the missing union_id. Do not consume its ID.
			incomplete = true
			continue
		}
		if ctx.Err() != nil {
			return errHistory
		}
		if err := h.emit(e); err != nil {
			return errHistory
		}
	}
	if incomplete {
		return errors.New("identity_unavailable")
	}
	return nil
}

func (m historyItem) event(app string, chat activeChat, scan *recoveryScan) (outEvent, bool) {
	ms, err := strconv.ParseInt(m.CreateTime, 10, 64)
	if err != nil || ms < scan.from || ms > scan.through || m.ID == "" || m.UpperMessageID != "" || m.Chat != chat.id || m.Deleted == nil || *m.Deleted ||
		m.Sender.SenderType != "user" || m.Sender.IDType != "open_id" || !strings.HasPrefix(m.Sender.ID, "ou_") {
		return outEvent{}, false
	}
	switch m.MsgType {
	case "text", "post", "image", "file", "audio", "media":
	default:
		return outEvent{}, false
	}
	mentions := m.mentionList()
	text, resources := parseMessageContent(m.MsgType, m.Body.Content, mentions)
	if text == "" && len(resources) == 0 {
		return outEvent{}, false
	}
	return outEvent{Type: "message", AppID: app, ChatID: chat.id, ChatType: chat.kind, Sender: m.Sender.ID, SenderType: "user",
		MessageID: m.ID, ParentID: m.Parent, ThreadID: m.Thread, RootID: m.Root, CreateTimeMs: ms, Text: text, Resources: resources, Mentions: mentions}, true
}
