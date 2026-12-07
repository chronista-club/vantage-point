import { createStore, reconcile, flush } from "solid-js";
import type { SidebarState } from "../generated/SidebarState";

export function emptyState(): SidebarState {
	return {
		processes: [],
		activity: {
			node_online: false,
			repo_count: 0,
			running_repo_count: 0,
			hub: "",
			hub_nodes: [],
			hub_auth: "",
			presence: {},
			idle_timeout_minutes: 0n,
			update_available: false,
			update_applying: false,
			auth_in_flight: null,
			// `actions_rev: 0` = 未取得 = ACTIONS を取り込まない印。
			actions: [],
			actions_rev: 0,
			actions_atlases: [],
            actions_sidebar_settings: null,
            actions_sidebar_error: "",
			actions_scope: "",
			actions_error: "",
			actions_imported: false,
		},
		lanes_by_repo: {},
		devices_active: false,
		awaiting_input: {},
		canvas_unread: {},
	};
}

const [sidebar, setSidebarStore] = createStore<SidebarState>(emptyState());

export { sidebar };

export function applySidebarState(next: SidebarState): void {
	setSidebarStore(reconcile(next));
	// native dispatch が同じイベント内で snapshot を再読する前に確定する。
	flush();
}

/** Rust の `process:reorder` は re-push しないので、drop 直後にローカルで並びを更新する。 */
export function setCurrentsOrder(order: string[]): void {
	setSidebarStore(s => { s["currents_order"] = order });
}
