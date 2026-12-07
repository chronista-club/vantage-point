/**
 * 「今なにを」(now-line) の bundle 間 bridge（editor-host → sidebar、同一 document の CustomEvent）。
 * tee は console.ts の handleEvent で行う — chatview は表示中の lane にしか居らず背景 lane で無音になる。
 */

import type { EngineConversationEvent } from "./console";

export const SESSION_NOW_EVENT = "vp:session-now";

export type SessionNowDetail = {
	lane: string;
	session: number;
	text: string | null;
};

export function sessionNowKey(lane: string, session: number): string {
	return `${lane}#${session}`;
}

export function emitSessionNow(detail: SessionNowDetail): void {
	window.dispatchEvent(new CustomEvent(SESSION_NOW_EVENT, { detail }));
}

/** turn を閉じる event 種。chatview → console の import 向きの制約で、両者が依存できるこの bridge に置く。 */
export const TURN_CLOSING_KINDS = ["turn_completed", "error", "engine_exited"] as const satisfies readonly EngineConversationEvent["kind"][];

export const REPLAY_WATCHDOG_MS = 10_000;

export function isTurnClosingKind(kind: string): boolean {
	return (TURN_CLOSING_KINDS as readonly string[]).includes(kind);
}

export function onSessionNow(fn: (d: SessionNowDetail) => void): () => void {
	const handler = (e: Event) => fn((e as CustomEvent<SessionNowDetail>).detail);
	window.addEventListener(SESSION_NOW_EVENT, handler);
	return () => window.removeEventListener(SESSION_NOW_EVENT, handler);
}
