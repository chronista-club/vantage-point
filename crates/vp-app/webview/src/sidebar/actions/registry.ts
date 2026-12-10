import { DIRECTIVE_TABLE } from "../../shortcuts/chord-table";
import {
	runCaptureMode,
	runCodePane,
	runLaneSelectMode,
	runNewSub,
	runQuickPane,
	runRestart,
	runRightSidebarToggle,
	runSidebarForm,
	runSwitcher,
} from "./handlers";
import type { Action } from "./types";

const DIRECTIVE_TITLES: Record<string, string> = {
	f: "File Explorer を開く",
	p: "選択を Canvas に送る",
	r: "Restart（lane / process）",
	n: "New Sub を開く",
	s: "Lane / Repo 切替",
	d: "設定した枠を lane に追加（Chat / Console）",
	l: "Lane を番号で切替",
	b: "ACTIONS に思いつきを置く（バッファ）",
	"[": "左の peek を開く ⇄ 畳む（rail 列だけ）",
	"]": "右を rail ⇄ debug log に変身",
};

const DIRECTIVE_RUN: Record<string, () => void> = {
	f: runCodePane,
	r: runRestart,
	n: runNewSub,
	d: runQuickPane,
	s: runSwitcher,
	l: runLaneSelectMode,
	b: runCaptureMode,
	"[": runSidebarForm,
	"]": runRightSidebarToggle,
};

export const ACTIONS: Action[] = Object.entries(DIRECTIVE_TABLE).map(
	([key, entry]) => ({
		id: `directive.${key}`,
		key,
		title: DIRECTIVE_TITLES[key] ?? entry.description,
		description: entry.description,
		semantic: entry.semantic,
		run:
			DIRECTIVE_RUN[key] ??
			(() => console.warn(`[directive] no handler registered for ${key}`)),
	}),
);

export function actionByKey(key: string): Action | undefined {
	return ACTIONS.find((a) => a.key === key);
}

export function actionById(id: string): Action | undefined {
	return ACTIONS.find((a) => a.id === id);
}
