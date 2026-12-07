/** Scene hotkey。macOS は Cmd+Shift+3/4 を screenshot 用に system が先取りし WebView に届かないので、Ctrl+Shift で統一し Cmd は reject する。 */

import { sceneHotkeysOf } from "./app-pane-registry";
import { PRESET_CYCLE, applyAppScene, cycleAppScene } from "./app-panes";
import { toggleBoardForm, toggleBoardOpen } from "./board-view";

/** `event.key` は Shift で "1"→"!" 等に化ける（US/JIS 共通）ので物理位置の `event.code` で照合する。 */
const SCENE_HOTKEY_BY_CODE: Record<string, string> = sceneHotkeysOf(PRESET_CYCLE);

export function attachKeybindings(target: EventTarget = window): () => void {
	const handler = (event: Event): void => {
		const e = event as KeyboardEvent;
		if (!e.ctrlKey || e.metaKey || !e.shiftKey) return;

		const sceneId = SCENE_HOTKEY_BY_CODE[e.code];
		if (sceneId) {
			e.preventDefault();
			applyAppScene(sceneId);
			return;
		}

		if (e.code === "KeyB") {
			e.preventDefault();
			toggleBoardOpen();
			return;
		}
		if (e.code === "KeyN") {
			e.preventDefault();
			toggleBoardForm();
			return;
		}

		if (e.code === "BracketRight") {
			e.preventDefault();
			cycleAppScene(1);
		} else if (e.code === "BracketLeft") {
			e.preventDefault();
			cycleAppScene(-1);
		}
	};

	// capture phase で取って xterm.js 等の inner listener より先に判定する
	target.addEventListener("keydown", handler, true);
	return () => {
		target.removeEventListener("keydown", handler, true);
	};
}
