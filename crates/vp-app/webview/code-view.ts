// ⚠️ key は (repo, lane)。全 repo の root lane は同名なので、lane 名だけだと別 repo でも開いたままになる。

import { boardKeyOf } from "./lane-panes";

export type CodeViewState = {
	open: boolean;
};

export const DEFAULT_CODE_VIEW: CodeViewState = { open: false };

const states = new Map<string, CodeViewState>();

function stateOf(key: string): CodeViewState {
	return states.get(key) ?? DEFAULT_CODE_VIEW;
}

export function toggleOpen(s: CodeViewState): CodeViewState {
	return { ...s, open: !s.open };
}

interface CodeViewController {
	setActiveLane(address: string | null): void;
	toggle(): void;
	openFor(address: string): void;
}

let controller: CodeViewController | null = null;

export function toggleCodeOpen(): void {
	controller?.toggle();
}

export function installCodeView(): CodeViewController {
	let activeKey: string | null = null;

	const dispatchView = (key: string): void => {
		document.dispatchEvent(
			new CustomEvent("vp:code-view", {
				detail: { lane: key, open: stateOf(key).open },
			}),
		);
	};

	const setOpen = (key: string, next: CodeViewState): void => {
		states.set(key, next);
		dispatchView(key);
	};

	document.addEventListener("vp:restore-stowed-views", e => {
		const d = (e as CustomEvent<{ lane: string; ids: string[] }>).detail;
		if (d?.ids.includes("lane-code")) setOpen(d.lane, { open: true });
	});

	controller = {
		setActiveLane(address: string | null): void {
			const key = address === null ? null : boardKeyOf(address);
			if (key === activeKey) return;
			activeKey = key;
			if (key !== null) dispatchView(key);
		},
		toggle(): void {
			if (activeKey === null) {
				console.debug("[code-view] lane 不在のため toggle no-op");
				return;
			}
			setOpen(activeKey, toggleOpen(stateOf(activeKey)));
		},
		openFor(address: string): void {
			const key = boardKeyOf(address);
			if (!stateOf(key).open) setOpen(key, { open: true });
		},
	};
	return controller;
}
