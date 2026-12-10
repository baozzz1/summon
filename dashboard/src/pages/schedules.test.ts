import { afterEach, describe, expect, test, vi } from 'vitest';
import type { ScheduleEdit, ScheduleView, StatusView, TurnsPage } from '../api/types';
import { store } from '../app/store';
import { editScheduleDialog, scheduleAgentOptions } from '../components/schedule';
import { setLanguage } from '../i18n';
import { SchedulesPage } from './schedules';

const baseSchedule: ScheduleView = {
  id: 'SCH-1',
  agent: 'starlight',
  chat_id: 'oc_00000000000000000000000000000001',
  chat_name: '示例群',
  kind: 'cron',
  spec: '30 9 * * 1-5',
  human: '每个工作日 09:30',
  next_fire: '2026-10-21T09:30:00+08:00',
  last_fired: '2026-10-20T09:30:00+08:00',
  prompt: '检查昨晚 CI 结果',
  output: 'result',
  context: 'resume',
  enabled: true,
  created_by: 'ou_00000000000000000000000000000001',
  editable: true,
  agent_options: ['arcadia', 'starlight'],
};

const pages: SchedulesPage[] = [];
const prevStatus = store.state.status;

afterEach(async () => {
  pages.splice(0).forEach((p) => p.remove());
  document.body.replaceChildren();
  store.state.status = prevStatus;
  localStorage.clear();
  vi.restoreAllMocks();
  await setLanguage('zh-CN');
});

function setAgents(agents: Array<{ alias: string; display: string }>) {
  const status: StatusView = {
    language: 'zh-CN',
    daemon: {
      version: '0.7.12',
      commit: '0000000',
      started_at: '2026-10-20T09:00:00+08:00',
      pid: 4242,
      autostart: 'on',
    },
    hostname: 'example-host',
    restart_pending: [],
    agents: agents.map((a) => ({
      alias: a.alias,
      name: a.alias,
      display: a.display,
      cli: 'claude',
      enabled: true,
      routable: true,
      credentials: 'ready',
      chats: 1,
    })),
    revisions: {},
  };
  store.state.status = status;
}

async function mountSchedules(
  initial: ScheduleView[],
  onEdit?: (params: { id: string; edit: ScheduleEdit }) => Promise<ScheduleView>,
) {
  let rows = initial.map((s) => ({ ...s, agent_options: [...s.agent_options] }));
  const call = vi.spyOn(store, 'call').mockImplementation(async (method, params) => {
    if (method === 'schedules.list') return rows;
    if (method === 'schedules.edit') {
      const p = params as { id: string; edit: ScheduleEdit };
      if (onEdit) return await onEdit(p);
      const cur = rows.find((r) => r.id === p.id)!;
      const next: ScheduleView = { ...cur, agent: p.edit.agent ?? cur.agent };
      rows = rows.map((r) => (r.id === p.id ? next : r));
      return next;
    }
    if (method === 'schedules.check_when') {
      return { ok: true, human: '每个工作日 09:30', next: ['2026-10-21T09:30:00+08:00'] };
    }
    if (method === 'turns.list') {
      return { turns: [], more: false };
    }
    throw new Error(`unexpected method: ${method}`);
  });
  const refreshStatus = vi.spyOn(store, 'refreshStatus').mockResolvedValue([]);
  const page = new SchedulesPage();
  pages.push(page);
  document.body.append(page);
  await vi.waitFor(() => expect(page.loading).toBe(false));
  await page.updateComplete;
  return { page, call, refreshStatus };
}

describe('定时任务快速切换执行 Agent', () => {
  test('disambiguates_duplicate_display_names_with_alias', () => {
    const opts = scheduleAgentOptions(
      { agent: 'starlight', agent_options: ['arcadia', 'starlight', 'starlight-alt'] },
      (alias) => (alias === 'arcadia' ? '阿卡迪亚' : '星光'),
    );
    expect(opts).toEqual([
      { value: 'arcadia', label: '阿卡迪亚' },
      { value: 'starlight', label: '星光 (starlight)' },
      { value: 'starlight-alt', label: '星光 (starlight-alt)' },
    ]);
  });

  test('switches_agent_moves_group_clears_runs_cache_and_refreshes_status', async () => {
    setAgents([
      { alias: 'starlight', display: '星光' },
      { alias: 'arcadia', display: '阿卡迪亚' },
    ]);
    const { page, call, refreshStatus } = await mountSchedules([baseSchedule]);
    page.runs.set('SCH-1', { open: true, loading: false, turns: [] });

    expect(page.querySelector('#sg-starlight')).not.toBeNull();
    expect(page.querySelector('#sg-arcadia')).toBeNull();

    const select = page.querySelector<HTMLSelectElement>('.sched-agent-select select')!;
    expect(select).not.toBeNull();
    expect(select.value).toBe('starlight');
    expect([...select.options].map((o) => [o.value, o.textContent])).toEqual([
      ['arcadia', '阿卡迪亚'],
      ['starlight', '星光'],
    ]);

    select.value = 'arcadia';
    select.dispatchEvent(new Event('change', { bubbles: true }));

    await vi.waitFor(() => expect(page.querySelector('#sg-arcadia')).not.toBeNull());
    expect(page.querySelector('#sg-starlight')).toBeNull();
    expect(page.runs.has('SCH-1')).toBe(false);
    expect(refreshStatus).toHaveBeenCalledWith(true);
    expect(call.mock.calls.filter(([m]) => m === 'schedules.edit')).toEqual([
      ['schedules.edit', { id: 'SCH-1', edit: { agent: 'arcadia' } }],
    ]);
    expect(document.body.textContent).toContain('#SCH-1 已切换为 阿卡迪亚 执行');
  });

  test('restores_select_value_and_shows_error_toast_on_failure', async () => {
    setAgents([
      { alias: 'starlight', display: '星光' },
      { alias: 'arcadia', display: '阿卡迪亚' },
    ]);
    const { page } = await mountSchedules([baseSchedule], async () => {
      throw new Error('无权限');
    });

    const select = page.querySelector<HTMLSelectElement>('.sched-agent-select select')!;
    select.value = 'arcadia';
    select.dispatchEvent(new Event('change', { bubbles: true }));

    await vi.waitFor(() => expect(document.body.textContent).toContain('切换失败'));
    await page.updateComplete;
    expect(page.querySelector<HTMLSelectElement>('.sched-agent-select select')!.value).toBe('starlight');
    expect(page.querySelector('#sg-starlight')).not.toBeNull();
  });

  test('omits_quick_switch_select_for_p2p_single_candidate_or_readonly_schedules', async () => {
    setAgents([
      { alias: 'starlight', display: '星光' },
      { alias: 'arcadia', display: '阿卡迪亚' },
    ]);
    const { page } = await mountSchedules([
      { ...baseSchedule, id: 'SCH-P2P', agent_options: [] },
      { ...baseSchedule, id: 'SCH-ONE', agent_options: ['starlight'] },
      { ...baseSchedule, id: 'SCH-RO', editable: false, agent_options: ['arcadia', 'starlight'] },
    ]);

    expect(page.querySelectorAll('.sched-agent-select')).toHaveLength(0);
  });

  test('edit_dialog_supports_switching_agent_and_hides_field_when_unavailable', async () => {
    const call = vi.fn(async (method: string, params: unknown) => {
      if (method === 'schedules.check_when') {
        return { ok: true, human: '每个工作日 09:30', next: ['2026-10-21T09:30:00+08:00'] };
      }
      if (method === 'schedules.edit') {
        const p = params as { id: string; edit: ScheduleEdit };
        return { ...baseSchedule, agent: p.edit.agent ?? baseSchedule.agent };
      }
      throw new Error(method);
    });

    // 有多候选时显示执行 Agent 选择框并提交修改
    const dlgPromise = editScheduleDialog(call as never, baseSchedule, (a) => (a === 'arcadia' ? '阿卡迪亚' : '星光'));
    const dlg = document.querySelector<HTMLDialogElement>('dialog.dlg')!;
    const select = dlg.querySelector<HTMLSelectElement>('select.select')!;
    expect(select).not.toBeNull();
    expect(select.value).toBe('starlight');

    select.value = 'arcadia';
    select.dispatchEvent(new Event('change', { bubbles: true }));
    dlg.querySelector<HTMLButtonElement>('.btn-primary')!.click();

    const updated = await dlgPromise;
    expect(updated?.agent).toBe('arcadia');
    expect(call).toHaveBeenCalledWith('schedules.edit', { id: 'SCH-1', edit: { agent: 'arcadia' } });

    // p2p / 无其他候选时不渲染 Agent 选择框
    const p2pPromise = editScheduleDialog(call as never, { ...baseSchedule, agent_options: [] });
    const p2pDlg = document.querySelector<HTMLDialogElement>('dialog.dlg')!;
    expect(p2pDlg.querySelector('select.select')).toBeNull();
    p2pDlg.querySelector<HTMLButtonElement>('.dlg-foot .btn')!.click();
    await p2pPromise;
  });

  test('renders_english_labels_when_language_is_en', async () => {
    await setLanguage('en');
    setAgents([
      { alias: 'starlight', display: 'Starlight' },
      { alias: 'arcadia', display: 'Arcadia' },
    ]);
    const { page } = await mountSchedules([baseSchedule]);
    const select = page.querySelector<HTMLSelectElement>('.sched-agent-select select')!;
    expect(select.getAttribute('aria-label')).toBe('Switch agent for #SCH-1');
  });

  test('keeps_agent_group_order_stable_after_switching_an_item_across_groups', async () => {
    setAgents([
      { alias: 'arcadia', display: '阿卡迪亚' },
      { alias: 'starlight', display: '星光' },
    ]);
    const { page } = await mountSchedules([
      { ...baseSchedule, id: 'SCH-1', agent: 'arcadia' },
      { ...baseSchedule, id: 'SCH-2', agent: 'arcadia' },
      { ...baseSchedule, id: 'SCH-3', agent: 'starlight' },
    ]);

    const groupIds = () => [...page.querySelectorAll<HTMLElement>('.sched-group h2')].map((el) => el.id);
    expect(groupIds()).toEqual(['sg-arcadia', 'sg-starlight']);

    const firstSelect = page.querySelector<HTMLSelectElement>('#s-SCH-1 .sched-agent-select select')!;
    firstSelect.value = 'starlight';
    firstSelect.dispatchEvent(new Event('change', { bubbles: true }));

    await vi.waitFor(() => {
      const starlightGroup = page.querySelector('#sg-starlight')?.closest('.sched-group');
      expect(starlightGroup?.querySelector('#s-SCH-1')).not.toBeNull();
    });
    expect(groupIds()).toEqual(['sg-arcadia', 'sg-starlight']);
  });

  test('drops_inflight_runs_response_from_previous_agent_after_switch', async () => {
    setAgents([
      { alias: 'arcadia', display: '阿卡迪亚' },
      { alias: 'starlight', display: '星光' },
    ]);
    let resolveRuns!: (v: TurnsPage) => void;
    const runsPending = new Promise<TurnsPage>((r) => {
      resolveRuns = r;
    });

    const rows: ScheduleView[] = [{ ...baseSchedule }];
    vi.spyOn(store, 'call').mockImplementation(async (method, params) => {
      if (method === 'schedules.list') return rows.map((r) => ({ ...r }));
      if (method === 'turns.list') return await runsPending;
      if (method === 'schedules.edit') {
        const p = params as { id: string; edit: ScheduleEdit };
        const updated = { ...rows[0]!, agent: p.edit.agent ?? rows[0]!.agent };
        rows[0] = updated;
        return updated;
      }
      throw new Error(method);
    });
    vi.spyOn(store, 'refreshStatus').mockResolvedValue([]);

    const page = new SchedulesPage();
    pages.push(page);
    document.body.append(page);
    await vi.waitFor(() => expect(page.loading).toBe(false));
    await page.updateComplete;

    // 展开最近执行，发起旧 agent 的 turns.list（挂起未返回）
    const details = page.querySelector<HTMLDetailsElement>('#s-SCH-1 details.sched-runs')!;
    details.open = true;
    details.dispatchEvent(new Event('toggle'));
    await vi.waitFor(() => expect(page.runs.get('SCH-1')?.loading).toBe(true));

    // 在 turns.list 返回前快速切换执行 Agent
    const select = page.querySelector<HTMLSelectElement>('#s-SCH-1 .sched-agent-select select')!;
    select.value = 'arcadia';
    select.dispatchEvent(new Event('change', { bubbles: true }));
    await vi.waitFor(() => expect(page.querySelector('#sg-arcadia')).not.toBeNull());
    expect(page.runs.has('SCH-1')).toBe(false);

    // 旧 agent 的 turns.list 此时返回，必须被丢弃
    resolveRuns({
      turns: [
        {
          agent: 'starlight',
          chat_id: baseSchedule.chat_id,
          tag: 'g1',
          origin: 'schedule',
          schedule: 'SCH-1',
          message_id: 'om_00000000000000000000000000000001',
          started_at_ms: 1700000000000,
          ended_at_ms: 1700000005000,
          end: 'done',
          tool_steps: 1,
        },
      ],
      more: false,
    });
    await Promise.resolve();
    await Promise.resolve();
    await page.updateComplete;

    expect(page.runs.has('SCH-1')).toBe(false);
    expect(page.querySelector<HTMLDetailsElement>('#s-SCH-1 details.sched-runs')?.open).toBe(false);
  });
});
