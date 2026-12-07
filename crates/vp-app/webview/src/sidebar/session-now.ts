/**
 * `store.ts` は Rust push を reconcile で全体差し替えするので、client-local な now-line は別 store に置く。
 */
import { createStore } from "solid-js";
import { sessionNowKey } from "../../session-now-bridge";

const [sessionNow, setSessionNow] = createStore<
	Record<string, string | undefined>
>({});

export { sessionNow };

export function applySessionNow(
	lane: string,
	session: number,
	text: string | null,
): void {
	setSessionNow(s => { s[sessionNowKey(lane, session)] = text ?? undefined });
}
