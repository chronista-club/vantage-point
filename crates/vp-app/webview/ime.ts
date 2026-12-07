/**
 * IME の打鍵か。Blink/Gecko は確定 keydown が compositionend より前で isComposing: true、WebKit（WKWebView）は後に来て
 * isComposing が既に false で keyCode 229 だけが立つ — 二段ガードが要る（deprecated の keyCode は意図的）。
 */
export function isImeKeystroke(e: {
	isComposing?: boolean;
	keyCode?: number;
}): boolean {
	return e.isComposing === true || e.keyCode === 229;
}
