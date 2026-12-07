// `navigator.clipboard` は WebView の permission policy で silent fail することがあるので、Rust の `copy` IPC を fallback に併用する。
// ⚠️ この二段は 1 箇所に置く（main / sidebar 両 bundle が共有。片方だけ直すと特定の窓で黙って落ちる）。
export function copyText(text: string): void {
	const fallback = () => {
		const ipc = (window as unknown as { ipc?: { postMessage(m: string): void } })
			.ipc;
		ipc?.postMessage(JSON.stringify({ t: "copy", d: text }));
	};
	try {
		navigator.clipboard.writeText(text).catch(fallback);
	} catch {
		fallback();
	}
}
