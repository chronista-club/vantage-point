import { createSignal } from "solid-js";

export type SidebarForm = "full" | "slim";

const [sidebarForm, setSidebarForm] = createSignal<SidebarForm>("full");

export { sidebarForm };

function applyForm(next: SidebarForm): void {
	setSidebarForm(next);
	document
		.getElementById("sidebar-root")
		?.classList.toggle("slim", next === "slim");
	// bundle が別なので import でなく document の CustomEvent で shell-layout.ts に伝える。
	document.dispatchEvent(
		new CustomEvent("vp:sidebar-form", { detail: { form: next } }),
	);
}

function adoptRestore(d: { form?: string } | null | undefined): void {
	if (d?.form === "slim" || d?.form === "full") applyForm(d.form);
}

/**
 * main bundle の shell-layout.ts が先に評価され、listener を張る前に復元が撃たれ得る。
 * そのため listener と `window.__vpShellRestore` の引き取りを両方行う（二重適用は無害）。
 */
export function installSidebarFormRestore(): void {
	document.addEventListener("vp:shell-restore", (e) => {
		adoptRestore((e as CustomEvent<{ form?: string }>).detail);
	});
	adoptRestore(
		(globalThis as unknown as { __vpShellRestore?: { form?: string } })
			.__vpShellRestore,
	);
}

export function toggleSidebarForm(): void {
	applyForm(sidebarForm() === "full" ? "slim" : "full");
}

export function expandSidebar(): void {
	if (sidebarForm() === "slim") applyForm("full");
}

export function collapseSidebar(): void {
	if (sidebarForm() === "full") applyForm("slim");
}

/**
 * 形の変更は常に永続化されるので、一時展開は必ず戻す（戻し忘れると slim が復活しない）。
 * 区画を選んだ場合は新しい行で編集が始まるので畳まない。
 */
export function formToRestoreOnExit(
	before: SidebarForm | null,
	selected: boolean,
): SidebarForm | null {
	if (before !== "slim") return null;
	if (selected) return null;
	return "slim";
}
