// Action Memory: mem_1ChqEmwUBZ3HRR1VvdvffT
import { afterEach, beforeAll, expect, it } from 'vitest';
import { build } from 'esbuild';
import { Window } from 'happy-dom';
import { testPath } from '../../test-utils/paths';
import { solidTestPlugin, callDom, evalDom } from '../../test-utils/solid';
let bundle: string;
const windows: Window[] = [];
type Probe = Window & {
 sent: { t: string; path?: string; address?: string }[];
 select(lane: string | null, devices?: boolean, worldAvailable?: boolean, repoAvailable?: boolean): void;
 click(rail: string): void;
 route(): string;
 leave(): void;
 closeSettings(): void;
};
beforeAll(async () => {
 const result = await build({ stdin: { contents: `
 import { createRoot } from 'solid-js';
 import { applySidebarState, emptyState } from './store';
 import { clickRail, useRouteSync, currentRoute, leaveDevices, leaveSettings } from './route-store';
 const lane = (repo, name = 'lead') => ({ address: { repo, name, key: repo + '/lane/' + name }, state: 'running', agent: 'claude', pid: 1 });
 window.sent = [];
 window.ipc = { postMessage: m => window.sent.push(JSON.parse(m)) };
 window.select = (active, devices = false, worldAvailable = true, repoAvailable = true) => applySidebarState({ ...emptyState(),
  activity: { ...emptyState().activity, world_path: '/world-config' },
  active_lane_address: active, devices_active: devices,
  processes: [{ path: '/repo', name: 'repo', state: 'running', expanded: true }],
  lanes_by_repo: { '/repo': repoAvailable ? [lane('repo'), lane('repo', 'worker')] : [], '/world-config': worldAvailable ? [lane('world')] : [] }
 });
 window.select(window.initialLane ?? 'repo/lane/lead');
 createRoot(() => useRouteSync());
 window.click = clickRail; window.route = currentRoute; window.leave = leaveDevices; window.closeSettings = leaveSettings;
 `, resolveDir: testPath(import.meta.url), loader: 'tsx' }, bundle: true, write: false,
 format: 'iife', platform: 'browser', preserveSymlinks: true, plugins: [solidTestPlugin()],
 define: { 'process.env.NODE_ENV': '"production"' } });
 bundle = result.outputFiles[0].text;
});
afterEach(async () => { for (const win of windows.splice(0)) await win.happyDOM.abort(); });
function fixture(initialLane?: string, reloadFrom?: Probe): Probe {
 const win = new Window({ settings: { enableJavaScriptEvaluation: true, suppressInsecureJavaScriptEnvironmentWarning: true } }) as unknown as Probe;
 if (initialLane) (win as unknown as { initialLane: string }).initialLane = initialLane;
 if (reloadFrom) for (let i = 0; i < reloadFrom.sessionStorage.length; i++) {
  const key = reloadFrom.sessionStorage.key(i)!;
  win.sessionStorage.setItem(key, reloadFrom.sessionStorage.getItem(key)!);
 }
 windows.push(win); evalDom(win, bundle); return win;
}
it('Lanes → World → Lanes はそれぞれの lane を IPC で選び直す', () => {
 const w = fixture();
 callDom(w, () => w.click('world'));
 expect(w.sent.at(-1)).toEqual({ t: 'lane:select', path: '/world-config', address: 'world/lane/lead' });
 callDom(w, () => w.select('world/lane/lead'));
 expect(w.route()).toBe('/world');
 callDom(w, () => w.click('lanes'));
 expect(w.sent.at(-1)).toEqual({ t: 'lane:select', path: '/repo', address: 'repo/lane/lead' });
 expect(w.route()).toBe('/lanes/repo/lane/lead');
});
it('World → Devices → 閉じる は World を復元する', () => {
 const w = fixture();
 callDom(w, () => w.select('world/lane/lead'));
 callDom(w, () => w.click('devices'));
 callDom(w, () => w.select(null, true));
 callDom(w, () => w.leave());
 expect(w.sent.at(-1)).toEqual({ t: 'lane:select', path: '/world-config', address: 'world/lane/lead' });
 expect(w.route()).toBe('/world');
});
it('World rail は既存 LaneRow と peer 一覧を持ち、要求の flag を独立表示する', async () => {
 const result = await build({ stdin: { contents: `
 import { render } from '@solidjs/web';
 import { createComponent } from 'solid-js';
 import { SHELL_RAIL_REGISTRY } from './Shell';
 import { applySidebarState, emptyState } from './store';
 applySidebarState({ ...emptyState(), activity: { ...emptyState().activity, world_path: '/world-config', hub_nodes: [{ handle: 'peer.local', connected: true, endpoints_count: 1 }] },
 lanes_by_repo: { '/world-config': [{ address: { repo: 'world', name: 'lead', key: 'world/lane/lead' }, state: 'running', agent: 'claude', pid: 1 }] }, awaiting_input: { 'world/lane/lead': true } });
 const world = SHELL_RAIL_REGISTRY.find(r => r.id === 'world');
 render(() => world?.peek && createComponent(world.peek, {}), document.getElementById('peek'));
 render(() => world?.icon && createComponent(world.icon, {}), document.getElementById('icon'));
 render(() => createComponent(SHELL_RAIL_REGISTRY.find(r => r.id === 'lanes').icon, {}), document.getElementById('lanes-icon'));
 `, resolveDir: testPath(import.meta.url), loader: 'tsx' }, bundle: true, write: false, format: 'iife', platform: 'browser', preserveSymlinks: true, plugins: [solidTestPlugin()], define: { 'process.env.NODE_ENV': '"production"' } });
 const w = new Window({ settings: { enableJavaScriptEvaluation: true, suppressInsecureJavaScriptEnvironmentWarning: true } }); windows.push(w);
 w.document.body.innerHTML = '<div id="peek"></div><div id="icon"></div><div id="lanes-icon"></div>';
 evalDom(w, result.outputFiles[0].text);
 expect(w.document.querySelector('[data-address="world/lane/lead"]')).not.toBeNull();
 expect(w.document.getElementById('peek')?.textContent).toContain('peer.local');
 expect(w.document.querySelector('#icon .vp-rail-flag')).not.toBeNull();
 expect(w.document.querySelector('#lanes-icon .vp-rail-flag')).toBeNull();
 expect((w.document.querySelector('#icon iconify-icon') as unknown as {icon: string})?.icon).toBe('ph:globe-hemisphere-west');
});
it('World の応答前に Lanes へ戻っても復帰 IPC を省略しない', () => {
 const w = fixture();
 callDom(w, () => w.click('world'));
 // Rust がまだ World の snapshot を返していない。
 callDom(w, () => w.click('lanes'));
 expect(w.sent.map(m => m.address)).toEqual(['world/lane/lead', 'repo/lane/lead']);
});

it('World の名簿が遅れて届いても、明示した World 選択だけを実行する', () => {
 const w = fixture();
 callDom(w, () => w.select('repo/lane/lead', false, false));
 callDom(w, () => w.click('world'));
 expect(w.sent).toEqual([]);
 callDom(w, () => w.select('repo/lane/lead', false, true));
 expect(w.sent.at(-1)).toEqual({ t: 'lane:select', path: '/world-config', address: 'world/lane/lead' });
});

it('World 待ち中に通常 repo の初回選択が先着しても明示選択を失わない', () => {
 const w = fixture();
 callDom(w, () => w.select(null, false, false));
 callDom(w, () => w.click('world'));
 callDom(w, () => w.select('repo/lane/lead', false, false));
 expect(w.route()).toBe('/world');
 callDom(w, () => w.select('repo/lane/lead', false, true));
 expect(w.sent.at(-1)).toEqual({ t: 'lane:select', path: '/world-config', address: 'world/lane/lead' });
});
it('World 表示中の reload 後も最後の通常 sub へ戻る', () => {
 const before = fixture();
 callDom(before, () => before.select('repo/lane/worker'));
 callDom(before, () => before.click('world'));
 callDom(before, () => before.select('world/lane/lead'));
 const after = fixture('world/lane/lead', before);
 callDom(after, () => after.click('lanes'));
 expect(after.sent.at(-1)).toEqual({ t: 'lane:select', path: '/repo', address: 'repo/lane/worker' });
});

it('World の名簿と通常 repo 初回選択が同時に届いても応答まで World を保つ', () => {
 const w = fixture();
 callDom(w, () => w.select(null, false, false));
 callDom(w, () => w.click('world'));
 callDom(w, () => w.select('repo/lane/lead', false, true));
 expect(w.route()).toBe('/world');
 expect(w.sent.at(-1)?.address).toBe('world/lane/lead');
 callDom(w, () => w.select('world/lane/lead'));
 expect(w.route()).toBe('/world');
});
it('World 待ち中に別 rail を選んだら遅延到着で World を選ばない', () => {
 const w = fixture();
 callDom(w, () => w.select(null, false, false));
 callDom(w, () => w.click('world'));
 callDom(w, () => w.click('actions'));
 callDom(w, () => w.select('repo/lane/lead', false, true));
 expect(w.route()).toBe('/actions');
 expect(w.sent).toEqual([]);
});

it('World 待ち中に Settings を往復しても復帰時に World を選ぶ', () => {
 const w = fixture();
 callDom(w, () => w.select('repo/lane/lead', false, false));
 callDom(w, () => w.click('world'));
 callDom(w, () => w.click('settings'));
 callDom(w, () => w.select('repo/lane/lead', false, true));
 callDom(w, () => w.closeSettings());
 expect(w.route()).toBe('/world');
 expect(w.sent.at(-1)?.address).toBe('world/lane/lead');
});
it('通常 repo の名簿未着で Lanes に戻っても到着後に選択を実行する', () => {
 const w = fixture('world/lane/lead');
 callDom(w, () => w.select('world/lane/lead', false, true, false));
 callDom(w, () => w.click('lanes'));
 expect(w.sent).toEqual([]);
 callDom(w, () => w.select('world/lane/lead', false, true, true));
 expect(w.sent.at(-1)).toEqual({ t: 'lane:select', path: '/repo', address: 'repo/lane/lead' });
});

it('World 選択の応答より後に開いた Settings を応答で閉じない', () => {
 const w = fixture();
 callDom(w, () => w.click('world'));
 callDom(w, () => w.click('settings'));
 callDom(w, () => w.select('world/lane/lead'));
 expect(w.route()).toBe('/settings');
 callDom(w, () => w.closeSettings());
 expect(w.route()).toBe('/world');
});
it('遅延した Lanes 復帰は Actions を選んだ後には実行しない', () => {
 const w = fixture('world/lane/lead');
 callDom(w, () => w.select('world/lane/lead', false, true, false));
 callDom(w, () => w.click('lanes'));
 callDom(w, () => w.click('actions'));
 callDom(w, () => w.select('world/lane/lead', false, true, true));
 expect(w.route()).toBe('/actions');
 expect(w.sent).toEqual([]);
});

it('応答待ちで現在の lane が無くなっても未送信の World 要求を保持する', () => {
 const w = fixture();
 callDom(w, () => w.select('repo/lane/lead', false, false));
 callDom(w, () => w.click('world'));
 callDom(w, () => w.select(null, false, false));
 callDom(w, () => w.select(null, false, true));
 expect(w.sent.at(-1)?.address).toBe('world/lane/lead');
});

it('World 待ち中に Devices を訪れて戻ると一度だけ World を選ぶ', () => {
 const w = fixture();
 callDom(w, () => w.select('repo/lane/lead', false, false));
 callDom(w, () => w.click('world'));
 callDom(w, () => w.click('devices'));
 callDom(w, () => w.select(null, true, true));
 callDom(w, () => w.leave());
 expect(w.route()).toBe('/world');
 expect(w.sent.filter(m => m.t === 'lane:select')).toEqual([{ t: 'lane:select', path: '/world-config', address: 'world/lane/lead' }]);
});
