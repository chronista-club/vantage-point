import { createRotoNavigation } from './roto-navigation';
import { createEffect, createRoot, createSignal } from 'solid-js';
import { currentLanes, laneKnobHandler } from '../../midi-navigation';
import { pinFeedback, pinPadHandler, pinBlinker } from '../../midi-pins';
import type { FleetPayload, ScriptAction } from '../../fleet';
import { sidebar } from './store';
import { laneAddressKey } from './lane';
import { sendIpc } from './ipc';
import { pins, pinsReady, restoreMidiPins, setPin } from './midi-pin-store';
import { selectLaneByNumber } from './actions/handlers';

const selectTargetLane = (target: { path: string; address: string }) => {
  if (!sidebar.processes.find(p => p.path === target.path)?.expanded) {
    sendIpc({ t: 'process:toggle', path: target.path, expanded: true });
  }
  sendIpc({ t: 'lane:select', ...target });
};

const createHandler = () => laneKnobHandler(() => currentLanes(sidebar), target => {
  if (!sidebar.processes.find(p => p.path === target.path)?.expanded) {
    sendIpc({ t: 'process:toggle', path: target.path, expanded: true });
  }
  if (sidebar.active_lane_address !== target.address) {
    sendIpc({ t: 'lane:select', ...target });
  }
});

let selectLane = createHandler();
const [flashes, setFlashes] = createSignal<Record<number, number[]>>({});
const blink = pinBlinker((slot, color) => setFlashes(previous => {
  const next = {...previous};
  if (color) next[slot] = color; else delete next[slot];
  return next;
}));
const selectPin = pinPadHandler(selectLaneByNumber, {
  settings: pins,
  active: () => {
    if (sidebar.active_component || !sidebar.active_lane_address) return null;
    for (const [path, lanes] of Object.entries(sidebar.lanes_by_repo)) {
      if (lanes.some(l => laneAddressKey(l) === sidebar.active_lane_address)) {
        return {path, address: sidebar.active_lane_address};
      }
    }
    return null;
  },
  assign: setPin,
  notify: (slot, notice) => {
    const configured = pins().colors[slot];
    const color = notice === 'unavailable' ? '#ff3030' : configured === '#000000' ? '#ffffff' : configured;
    diagnosePin(slot, notice === 'registered' ? notice : sidebar.active_component ? 'component_active' :
      !sidebar.active_lane_address ? 'no_active_lane' : 'lane_not_found', color);
    blink.flash(slot, [1,3,5].map(offset => parseInt(color.slice(offset, offset + 2),16)));
  },
});
const [target, setTarget] = createSignal(document.documentElement.dataset.midiTarget === 'true');
window.addEventListener('vp:midi-target', e => {
  selectLane = createHandler();
  selectPin.cancel();
  blink.cancel();
  setTarget((e as CustomEvent<boolean>).detail);
});
window.addEventListener('pagehide', () => { selectPin.cancel(); blink.cancel(); });

window.addEventListener('vp:midi-settings', e => restoreMidiPins((e as CustomEvent).detail));
const restored = (window as unknown as {__vpMidiSettings?:unknown}).__vpMidiSettings;
if (restored !== undefined) restoreMidiPins(restored);

const roto = createRoot(() => createRotoNavigation());

/** Luau MIDI スクリプトからの論理アクション（`DeviceEvent::ScriptAction`）を処理する。 */
function handleScriptAction(action: ScriptAction | undefined): boolean {
  if (!action || typeof action !== 'object') return false;
  switch (action.type) {
    case 'select_pin': {
      if (Number.isInteger(action.slot) && action.slot >= 1 && action.slot <= 8) {
        selectLaneByNumber(action.slot);
      }
      return true;
    }
    case 'step_lane': {
      if (!Number.isInteger(action.delta) || action.delta === 0) return true;
      const lanes = currentLanes(sidebar);
      if (lanes.length === 0) return true;
      const active = lanes.findIndex(lane => lane.address === sidebar.active_lane_address);
      const index = active < 0 ? (action.delta > 0 ? 0 : lanes.length - 1) : active + action.delta;
      const dest = lanes[index];
      if (dest) selectTargetLane(dest);
      return true;
    }
    case 'select_lane': {
      if (typeof action.address === 'string' && action.address.length > 0) {
        const dest = currentLanes(sidebar).find(lane => lane.address === action.address);
        if (dest) selectTargetLane(dest);
      }
      return true;
    }
    case 'set_pane_share':
      // gallery の window.vpFleet へフォールスルーする
      return false;
    case 'toggle_editor':
    case 'step_editor_tab':
    case 'step_editor_bank':
    case 'set_editor_knob':
      // VP Editor（main bundle の editor/VpEditor.tsx、同じ window の listener）が拾う
      return false;
    default:
      return false;
  }
}

// entry.tsx の console bridge → 既存の t=console → Rust tracing (target=webview)。
function diagnosePin(slot: number, reason: string, color?: string): void {
  console.info('[midi:pin]', {
    pin: slot + 1, reason, target: target(), pinsReady: pinsReady(),
    active_component: sidebar.active_component ? {...sidebar.active_component} : null,
    active_lane_address: sidebar.active_lane_address ?? null,
    repo_keys: Object.keys(sidebar.lanes_by_repo),
    assigned_address: pins().slots[slot]?.address ?? null,
    ...(color ? {color} : {}),
  });
}

// This module belongs to the sidebar bundle, so it reads the same store as CURRENTs.
window.addEventListener('vp:midi-navigation', event => {
  const payload = (event as CustomEvent<FleetPayload>).detail;
  const e = payload.event;
  if (payload.port_name?.includes('LPD8') && e?.type === 'pad' && (e.velocity ?? 0) > 0 &&
    Number.isInteger(e.index) && e.index >= 0 && e.index < pins().slots.length) {
    diagnosePin(e.index, !target() ? 'target_inactive' : !pinsReady() ? 'settings_not_ready' : 'press');
  }
  if (!target()) { event.preventDefault(); return; }
  if (payload.kind === 'script_action') {
    if (handleScriptAction(payload.action)) event.preventDefault();
    return;
  }
  if (!pinsReady() && payload.port_name?.includes('LPD8') && payload.event?.type === 'pad') {
    event.preventDefault(); return;
  }
  if (roto.handle(payload) || selectLane(payload) || selectPin(payload)) event.preventDefault();
});

// The main bundle owns the single fleet feedback stream and combines these pad
// colors with the gallery's remaining controls. Retain the latest snapshot across load order.
createRoot(() => createEffect(() => {
  const currents = currentLanes(sidebar);
  const active_lane = sidebar.active_component ? null : (sidebar.active_lane_address ?? null);
  const pads = pinFeedback(pins(), sidebar.active_lane_address ?? null,
    new Set(currents.map(l => l.address))).map(pad =>
      flashes()[pad.index] ? {...pad, filled:true, color:flashes()[pad.index]} : pad);
  const enabled = target() && pinsReady();
  return { enabled, pads, active_lane, currents };
}, ({ enabled, pads, active_lane, currents }) => {
  (window as unknown as {__vpMidiPads?:unknown}).__vpMidiPads = {enabled, pads, active_lane, currents};
  window.dispatchEvent(new CustomEvent('vp:midi-pads', {detail:{enabled, pads, active_lane, currents}}));
}));
