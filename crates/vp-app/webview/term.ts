import { FitAddon } from "@xterm/addon-fit";
import { ProgressAddon } from "@xterm/addon-progress";
import { Unicode11Addon } from "@xterm/addon-unicode11";
import { UnicodeGraphemesAddon } from "@xterm/addon-unicode-graphemes";
import { WebLinksAddon } from "@xterm/addon-web-links";
import { WebglAddon } from "@xterm/addon-webgl";
import { Terminal } from "@xterm/xterm";
import { observeConsoleOutput } from "./codex-mode-handoff";
import { observeTerminalUrls } from "./lane-link-discovery";
import type { TermPushHandlers } from "./dispatch";
import { termHostId } from "./lane-panes";

/** wry が注入する IPC。install 時ではなく **呼ぶ時に** 引く（注入が後の場合があるため）。 */
const ipc = () =>
	(window as unknown as { ipc?: { postMessage(m: string): void } }).ipc;

function post(payload: unknown): void {
	try {
		ipc()?.postMessage(JSON.stringify(payload));
	} catch (_) {
	}
}

function dbg(msg: string): void {
	post({ t: "debug", msg });
}

type CursorStyle = "bar" | "block" | "underline";

interface TerminalTokens {
	fontSize: number;
	lineHeight: number;
	letterSpacing: number;
	fontFamily: string;
	cursorStyle: CursorStyle;
}

const TERMINAL_FONT_SIZE_FALLBACK = 16;
const TERMINAL_LINE_HEIGHT_FALLBACK = 1.15;
const TERMINAL_LETTER_SPACING_FALLBACK = 0;
const TERMINAL_CURSOR_STYLE_FALLBACK: CursorStyle = "bar";
const TERMINAL_CURSOR_STYLES = new Set<string>(["bar", "block", "underline"]);

interface LaneInstance {
	address: string;
	session: number;
	isRootHost: boolean;
	term: Terminal;
	fitAddon: FitAddon;
	writeOutput: (bytes: Uint8Array) => void;
	sendResize: () => void;
	container: HTMLDivElement;
	ro: ResizeObserver;
	webglAddon: WebglAddon | null;
	webglCleanup: (() => void) | null;
}

export function installTerm(): TermPushHandlers {
	// OKLCH は xterm.js の color parser が解釈できないので、probe 要素の computed color から hex に降ろす。
	const probe = document.createElement("span");
	probe.style.position = "absolute";
	probe.style.visibility = "hidden";
	document.body.appendChild(probe);

	const resolveHex = (varName: string, fallback: string): string => {
		probe.style.color = `var(${varName}, ${fallback})`;
		const rgb = getComputedStyle(probe).color;
		const m = rgb.match(/rgba?\((\d+),\s*(\d+),\s*(\d+)/);
		if (!m) return fallback;
		return `#${[m[1], m[2], m[3]]
			.map((n) => Number(n).toString(16).padStart(2, "0"))
			.join("")}`;
	};

	const theme = {
		background: resolveHex("--color-surface-bg-base", "#0F1128"),
		foreground: resolveHex("--color-text-primary", "#EDEEF4"),
		cursor: resolveHex("--color-brand-primary", "#7D6BC2"),
		cursorAccent: resolveHex("--color-surface-bg-base", "#0F1128"),
		selectionBackground: resolveHex("--color-brand-primary-subtle", "#2C2843"),
		black: resolveHex("--terminal-ansi-black", "#1E1E2E"),
		red: resolveHex("--terminal-ansi-red", "#F38BA8"),
		green: resolveHex("--terminal-ansi-green", "#A6E3A1"),
		yellow: resolveHex("--terminal-ansi-yellow", "#F9E2AF"),
		blue: resolveHex("--terminal-ansi-blue", "#89B4FA"),
		magenta: resolveHex("--terminal-ansi-magenta", "#F5C2E7"),
		cyan: resolveHex("--terminal-ansi-cyan", "#94E2D5"),
		white: resolveHex("--terminal-ansi-white", "#BAC2DE"),
		brightBlack: resolveHex("--terminal-ansi-bright-black", "#585B70"),
		brightRed: resolveHex("--terminal-ansi-bright-red", "#F38BA8"),
		brightGreen: resolveHex("--terminal-ansi-bright-green", "#A6E3A1"),
		brightYellow: resolveHex("--terminal-ansi-bright-yellow", "#F9E2AF"),
		brightBlue: resolveHex("--terminal-ansi-bright-blue", "#89B4FA"),
		brightMagenta: resolveHex("--terminal-ansi-bright-magenta", "#F5C2E7"),
		brightCyan: resolveHex("--terminal-ansi-bright-cyan", "#94E2D5"),
		brightWhite: resolveHex("--terminal-ansi-bright-white", "#FFFFFF"),
	};

	// WKWebView は宣言内の var() chain を invalidate するので、use site で 2 段 var() を並べて probe する。
	probe.style.fontFamily = "var(--vp-font-mono), var(--typography-family-mono)";
	const monoFamily =
		(getComputedStyle(probe).fontFamily || "").trim() ||
		`'UDEV Gothic NF', monospace`;
	probe.remove();

	function readTerminalTokens(): TerminalTokens {
		const cs = getComputedStyle(document.documentElement);
		const fontSize = Number.parseFloat(cs.getPropertyValue("--terminal-font-size"));
		const lineHeight = Number.parseFloat(
			cs.getPropertyValue("--terminal-line-height"),
		);
		const letterSpacing = Number.parseFloat(
			cs.getPropertyValue("--terminal-letter-spacing"),
		);
		const fontFamilyRaw = (
			cs.getPropertyValue("--terminal-font-family") || ""
		).trim();
		const cursorRaw = (cs.getPropertyValue("--terminal-cursor-style") || "")
			.trim()
			.toLowerCase();
		return {
			fontSize:
				Number.isFinite(fontSize) && fontSize > 0
					? fontSize
					: TERMINAL_FONT_SIZE_FALLBACK,
			lineHeight:
				Number.isFinite(lineHeight) && lineHeight > 0
					? lineHeight
					: TERMINAL_LINE_HEIGHT_FALLBACK,
			letterSpacing: Number.isFinite(letterSpacing)
				? letterSpacing
				: TERMINAL_LETTER_SPACING_FALLBACK,
			fontFamily: fontFamilyRaw || monoFamily,
			cursorStyle: TERMINAL_CURSOR_STYLES.has(cursorRaw)
				? (cursorRaw as CursorStyle)
				: TERMINAL_CURSOR_STYLE_FALLBACK,
		};
	}

	const laneInstances = new Map<string, LaneInstance>();

	const instKey = (address: string, session: number) => `${address}#${session}`;

	// capture phase では preventDefault のみ呼ぶ（container 側の paste listener を生かすため）。
	document.addEventListener(
		"contextmenu",
		(e) => {
			e.preventDefault();
		},
		{ capture: true },
	);

	function ensureTermHost(session: number): HTMLElement | null {
		const id = `term-session-${session}`;
		const found = document.getElementById(id);
		if (found) return found;
		const parent = document.getElementById("lane-panes");
		if (!parent) return null;
		const host = document.createElement("div");
		host.id = id;
		host.className = "term-session-host";
		parent.appendChild(host);
		return host;
	}

	function createLaneInstance(
		address: string,
		session: number,
		isRoot: boolean,
	): LaneInstance | null {
		const host = ensureTermHost(session);
		if (!host) {
			console.error(`createLaneInstance: term host not found (session=${session})`);
			return null;
		}
		const container = document.createElement("div");
		container.className = "lane-pane";
		container.dataset.laneAddr = address;
		container.dataset.session = String(session);
		const tdiv = document.createElement("div");
		tdiv.className = "lane-term";
		container.appendChild(tdiv);
		host.appendChild(container);

		const tokens = readTerminalTokens();
		const term = new Terminal({
			// hidden 状態で fit すると cols が潰れ PTY まで極狭化するので、80×24 で初期化し可視時だけ fit する。
			cols: 80,
			rows: 24,
			fontFamily: tokens.fontFamily,
			fontSize: tokens.fontSize,
			lineHeight: tokens.lineHeight,
			cursorStyle: tokens.cursorStyle,
			scrollSensitivity: 5, // mouse wheel は xterm.js 側の制約で常に 1 行扱い
			smoothScrollDuration: 0, // smooth scroll は高速 scroll で cell 更新が飛び残骸が出る
			scrollback: 5000,
			allowProposedApi: true, // Unicode11Addon 等の proposed API に必要
			theme,
		});

		const fitAddon = new FitAddon();
		term.loadAddon(fitAddon);

		// ⚠️ widthProvider は WebglAddon の load より前に確定する（atlas は load 時の幅で構築される）。
		// proposed API の addon なので allowProposedApi: true が必須（無いと silent fail で幅がずれる）。
		try {
			term.loadAddon(new Unicode11Addon());
			term.unicode.activeVersion = "11";
		} catch (e) {
			console.warn(`[xterm:${address}] Unicode11Addon load failed:`, e);
		}
		try {
			term.loadAddon(new UnicodeGraphemesAddon());
			term.unicode.activeVersion = "15-graphemes";
		} catch (e) {
			console.warn(`[xterm:${address}] UnicodeGraphemesAddon load failed:`, e);
			try {
				term.unicode.activeVersion = "11";
			} catch (_) {}
		}

		let webglAddon: WebglAddon | null = null;
		let webglCleanup: (() => void) | null = null;
		try {
			const addon = new WebglAddon();
			webglAddon = addon;
			term.loadAddon(addon);
			addon.onContextLoss(() => {
				console.warn(`[xterm:${address}] WebGL context loss — DOM fallback`);
				addon.dispose();
			});
			// GPU context loss を伴わない atlas 破損は foreground 復帰時に clearTextureAtlas で作り直す。
			const onVisible = () => {
				if (document.visibilityState !== "visible") return;
				try {
					addon.clearTextureAtlas();
				} catch (_) {}
			};
			document.addEventListener("visibilitychange", onVisible);
			webglCleanup = () =>
				document.removeEventListener("visibilitychange", onVisible);
		} catch (e) {
			console.warn(`[xterm:${address}] WebGL unavailable:`, e);
		}

		try {
			const progressAddon = new ProgressAddon();
			term.loadAddon(progressAddon);
			progressAddon.onChange((p) => {
				console.log(`[osc9;4:${address}] state=${p.state} value=${p.value}`);
			});
		} catch (e) {
			console.warn(`[xterm:${address}] ProgressAddon load failed:`, e);
		}

		// 既定の window.open は WebView 内遷移になるので、`open-url` IPC で OS ブラウザを開く。
		try {
			term.loadAddon(
				new WebLinksAddon((event, uri) => {
					if (!event.metaKey && !event.ctrlKey) return;
					post({ t: "open-url", url: uri });
				}),
			);
		} catch (e) {
			console.warn(`[xterm:${address}] WebLinksAddon load failed:`, e);
		}

		// convertEol: true は描画ずれの原因なので有効にしない。

		term.open(tdiv);
		try {
			term.textarea?.setAttribute("autocomplete", "on");
		} catch (_) {}
		installOscHandlers(term, address);

		const COALESCE_MAX_BYTES = 65536;
		const outState = { queue: [] as Uint8Array[], bytes: 0, scheduled: false };
		function flushOutput(): void {
			outState.scheduled = false;
			if (outState.queue.length === 0) return;
			const merged = new Uint8Array(outState.bytes);
			let off = 0;
			for (const chunk of outState.queue) {
				merged.set(chunk, off);
				off += chunk.length;
			}
			outState.queue.length = 0;
			outState.bytes = 0;
			try {
				term.write(merged);
			} catch (_) {}
		}
		function writeOutput(bytes: Uint8Array): void {
			outState.queue.push(bytes);
			outState.bytes += bytes.length;
			if (outState.bytes >= COALESCE_MAX_BYTES) {
				flushOutput();
			} else if (!outState.scheduled) {
				outState.scheduled = true;
				requestAnimationFrame(flushOutput);
			}
		}

		function sendResize(): void {
			post({
				t: "term:resize",
				lane: address,
				session,
				cols: term.cols,
				rows: term.rows,
			});
		}

		// `.lane-pane` は display:none で生まれ生成時の clientWidth は常に 0 なので、初回 fit はここで行わず `syncSize` に任せる。

		term.onData((d) => {
			try {
				const bytes = new TextEncoder().encode(d);
				let bin = "";
				for (let i = 0; i < bytes.length; i++)
					bin += String.fromCharCode(bytes[i]);
				// 宛先 session を明示する（focus してから送る形はレースになる）。
				post({
					t: "term:write",
					lane: address,
					session,
					data: btoa(bin),
				});
			} catch (e) {
				dbg(`[lane:${address}#${session}] input send error: ${e}`);
			}
		});

		term.parser.registerOscHandler(52, (data) => {
			const idx = data.indexOf(";");
			if (idx < 0) return true;
			const pd = data.slice(idx + 1);
			if (pd === "?" || pd.length === 0) return true;
			try {
				const binary = atob(pd);
				const bytes = new Uint8Array(binary.length);
				for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
				post({ t: "copy", d: new TextDecoder("utf-8").decode(bytes) });
			} catch (_) {}
			return true;
		});

		function doCopy(): boolean {
			const sel = term.getSelection();
			if (!sel) return false;
			navigator.clipboard.writeText(sel).catch(() => {
				post({ t: "copy", d: sel });
			});
			return true;
		}
		function doPaste(): void {
			// navigator.clipboard.readText() は webview の permission policy で silent fail し得るので IPC fallback を常に併用する。
			try {
				navigator.clipboard
					.readText()
					.then((text) => {
						if (text) term.paste(text);
					})
					.catch(() => {
						post({ t: "paste:request" });
					});
			} catch (_) {
				post({ t: "paste:request" });
			}
		}
		term.attachCustomKeyEventHandler((e) => {
			if (e.type !== "keydown") return true;
			const key = (e.key || "").toLowerCase();
			if (
				(e.ctrlKey && e.key === "Insert" && !e.shiftKey) ||
				(e.metaKey && key === "c")
			) {
				if (doCopy()) return false;
			}
			if (
				(e.shiftKey && e.key === "Insert" && !e.ctrlKey) ||
				(e.ctrlKey && e.shiftKey && key === "v") ||
				(e.metaKey && key === "v")
			) {
				doPaste();
				return false;
			}
			if (e.ctrlKey && !e.shiftKey && !e.metaKey && key === "c") {
				if (term.hasSelection()) {
					doCopy();
					term.clearSelection();
					return false;
				}
			}
			return true;
		});
		container.addEventListener("contextmenu", (e) => {
			e.preventDefault();
			doPaste();
		});
		container.addEventListener("mouseup", () => {
			setTimeout(() => {
				const sel = term.getSelection();
				if (sel && sel.length > 0) doCopy();
			}, 0);
		});
		container.addEventListener("click", () => {
			try {
				term.focus();
			} catch (_) {}
		});

		const ro = new ResizeObserver(() => {
			if (!container.classList.contains("active") || container.clientWidth === 0)
				return;
			try {
				fitAddon.fit();
				sendResize();
			} catch (_) {}
		});
		ro.observe(container);

		return {
			address,
			session,
			isRootHost: isRoot,
			term,
			fitAddon,
			writeOutput,
			sendResize,
			container,
			ro,
			webglAddon,
			webglCleanup,
		};
	}

	function disposeInstance(key: string, info: LaneInstance): void {
		try {
			info.ro.disconnect();
			if (info.webglCleanup) {
				try {
					info.webglCleanup();
				} catch (_) {}
			}
			if (info.webglAddon) {
				try {
					info.webglAddon.dispose();
				} catch (_) {}
			}
			info.term.dispose();
			info.container.remove();
			const host = document.getElementById(`term-session-${info.session}`);
			if (host && host.childElementCount === 0) host.remove();
		} catch (e) {
			console.error("disposeInstance error:", e);
		}
		laneInstances.delete(key);
	}

	let shownLane: string | null = null;

	/**
	 * ResizeObserver は size 変化でしか発火しないので、可視になった契機で fit と sendResize を行う。
	 * rAF 2 段なのは display 切替の layout flush 前だと 0 幅で潰れるため。
	 */
	const syncSize = (targets: LaneInstance[], focus = false): void => {
		if (targets.length === 0) return;
		requestAnimationFrame(() =>
			requestAnimationFrame(() => {
				for (const info of targets) {
					try {
						if (info.container.clientWidth > 0) {
							info.fitAddon.fit();
							info.sendResize();
						}
					} catch (_) {}
				}
				if (!focus) return;
				try {
					(targets.find((i) => i.isRootHost) || targets[0]).term.focus();
				} catch (_) {}
			}),
		);
	};

	// root は付け替えで動くので isRoot は既存 instance にも毎回焼き直す（focus の優先にのみ使う）。
	const ensureLane = (
		address: string,
		session: number,
		isRoot: boolean,
	): void => {
		const key = instKey(address, session);
		const existing = laneInstances.get(key);
		if (existing) {
			existing.isRootHost = !!isRoot;
			return;
		}
		const inst = createLaneInstance(address, session, !!isRoot);
		if (inst) {
			laneInstances.set(key, inst);
			// 表示中 lane に後から生まれた instance はその場で active 化・同期する（しないと display:none の黒い pane になる）。
			if (address === shownLane) {
				inst.container.classList.add("active");
				syncSize([inst]);
			}
			dbg(`[lane:${key}] ensured`);
		}
	};

	const showLane = (address: string | null, isChat: boolean): void => {
		shownLane = address;
		// chat lane は xterm instance を持たないのが正常形なので isChat で placeholder を抑止する。
		let laneHasTerm = false;
		for (const [, info] of laneInstances) {
			if (info.address === address) {
				laneHasTerm = true;
				break;
			}
		}
		const hasContent = !!address && (isChat === true || laneHasTerm);
		document.getElementById("lane-empty")?.classList.toggle("active", !hasContent);
		const actives: LaneInstance[] = [];
		for (const [, info] of laneInstances) {
			const on = info.address === address;
			info.container.classList.toggle("active", on);
			if (on) actives.push(info);
		}
		syncSize(actives, true);
	};

	const removeLane = (address: string): void => {
		let removed = 0;
		for (const [key, info] of [...laneInstances]) {
			if (info.address !== address) continue;
			disposeInstance(key, info);
			removed++;
		}
		if (removed > 0) dbg(`[lane:${address}] removed (${removed} term)`);
	};

	const removeLaneSession = (address: string, session: number): void => {
		const key = instKey(address, session);
		const info = laneInstances.get(key);
		if (!info) return;
		disposeInstance(key, info);
		dbg(`[lane:${key}] term removed`);
	};

	const handleOutput = (address: string, session: number, b64: string, live = false): void => {
		const info = laneInstances.get(instKey(address, session));
		if (!info) return;
		let bytes: Uint8Array;
		try {
			const bin = atob(b64);
			bytes = new Uint8Array(bin.length);
			for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
		} catch (_) {
			return;
		}
		info.writeOutput(bytes);
		observeTerminalUrls(address, session, bytes);
		notifyActivity(address, session);
		observeConsoleOutput(address, session, bytes, live);
	};

	const lastActivityAt = new Map<string, number>();
	const notifyActivity = (address: string, session: number): void => {
		const key = instKey(address, session);
		const now = Date.now();
		if (now - (lastActivityAt.get(key) ?? 0) < 500) return;
		lastActivityAt.set(key, now);
		document.dispatchEvent(
			new CustomEvent("vp:pane-activity", {
				detail: { lane: address, id: termHostId(session) },
			}),
		);
	};

	const deliverPaste = (text: string): void => {
		if (!text) return;
		const actives = [...laneInstances.values()].filter((i) =>
			i.container.classList.contains("active"),
		);
		const target =
			actives.find((i) => i.term.textarea === document.activeElement) ||
			actives[0];
		if (!target) return;
		try {
			target.term.paste(text);
		} catch (e) {
			console.error("deliverPaste error:", e);
		}
	};

	// `vpTerminal.handleOutput` だけは高頻度 stream なので window に残す。
	Object.assign(window, {
		vpTerminal: { handleOutput },
		__vpLanes: laneInstances,
		showLane,
	});

	let lastTokens = readTerminalTokens();
	const tokenObserver = new MutationObserver(() => {
		const current = readTerminalTokens();
		const fontSizeChanged = current.fontSize !== lastTokens.fontSize;
		const lineHeightChanged = current.lineHeight !== lastTokens.lineHeight;
		const letterSpacingChanged =
			current.letterSpacing !== lastTokens.letterSpacing;
		const fontFamilyChanged = current.fontFamily !== lastTokens.fontFamily;
		const cursorStyleChanged = current.cursorStyle !== lastTokens.cursorStyle;
		const anyChanged =
			fontSizeChanged ||
			lineHeightChanged ||
			letterSpacingChanged ||
			fontFamilyChanged ||
			cursorStyleChanged;
		if (!anyChanged) return;
		lastTokens = current;
		const needsFit =
			fontSizeChanged ||
			lineHeightChanged ||
			letterSpacingChanged ||
			fontFamilyChanged;
		for (const [, info] of laneInstances) {
			try {
				if (fontSizeChanged) info.term.options.fontSize = current.fontSize;
				if (lineHeightChanged) info.term.options.lineHeight = current.lineHeight;
				if (letterSpacingChanged)
					info.term.options.letterSpacing = current.letterSpacing;
				if (fontFamilyChanged) info.term.options.fontFamily = current.fontFamily;
				if (cursorStyleChanged)
					info.term.options.cursorStyle = current.cursorStyle;
				// 可視 lane のみ fit (hidden lane を fit すると 0 幅で潰れ PTY を狭める)。
				if (needsFit && info.container.clientWidth > 0) {
					info.fitAddon.fit();
					info.sendResize();
				}
			} catch (_) {
			}
		}
	});
	tokenObserver.observe(document.documentElement, {
		attributes: true,
		attributeFilter: ["style"],
	});

	window.addEventListener("resize", () => {
		for (const [, info] of laneInstances) {
			if (
				info.container.classList.contains("active") &&
				info.container.clientWidth > 0
			) {
				try {
					info.fitAddon.fit();
					info.sendResize();
				} catch (_) {}
			}
		}
	});

	window.addEventListener(
		"keydown",
		(e) => {
			if (!(e.ctrlKey && e.shiftKey && (e.key === "C" || e.key === "c"))) return;
			for (const [, info] of laneInstances) {
				if (!info.container.classList.contains("active")) continue;
				const sel = info.term.getSelection();
				if (sel) {
					e.preventDefault();
					e.stopPropagation();
					navigator.clipboard.writeText(sel).catch(() => {
						post({ t: "copy", d: sel });
					});
				}
				break;
			}
		},
		true,
	);

	return { ensureLane, showLane, removeLane, removeLaneSession, deliverPaste };
}

export function parseOsc99(payload: string): {
	m: Record<string, string>;
	value: string;
} {
	const semi = payload.indexOf(";");
	const metaStr = semi >= 0 ? payload.substring(0, semi) : payload;
	const value = semi >= 0 ? payload.substring(semi + 1) : "";
	const m: Record<string, string> = {};
	for (const kv of metaStr.split(":")) {
		if (!kv) continue;
		const eq = kv.indexOf("=");
		if (eq > 0) m[kv.slice(0, eq)] = kv.slice(eq + 1);
		else m[kv] = "";
	}
	return { m, value };
}

export function fmtOsc99Keys(m: Record<string, string>): string {
	return Object.entries(m)
		.map(([k, v]) => (v === "" ? k : `${k}=${v}`))
		.join(" ");
}

export function parseOsc9(payload: string): {
	subcode: string | null;
	rest: string;
} {
	const semi = payload.indexOf(";");
	if (semi < 0) return { subcode: null, rest: payload };
	const head = payload.substring(0, semi);
	if (/^\d+$/.test(head)) {
		return { subcode: head, rest: payload.substring(semi + 1) };
	}
	return { subcode: null, rest: payload };
}

export function parseOsc777(payload: string): {
	title: string | null;
	body: string;
} {
	const parts = payload.split(";");
	if (parts[0] === "notify" && parts.length >= 2) {
		return { title: parts[1] || "", body: parts.slice(2).join(";") };
	}
	return { title: null, body: payload };
}

function installOscHandlers(term: Terminal, address: string): void {
	try {
		term.parser.registerOscHandler(9, (data) => {
			const payload = String(data || "");
			console.log(`[OSC 9] lane=${address} payload=${JSON.stringify(payload)}`);
			dbg(`[osc9:${address}] ${payload}`);
			try {
				const p = parseOsc9(payload);
				if (p.subcode != null) {
					dbg(
						`[osc9-keys:${address}] subcode=${p.subcode} rest=${JSON.stringify(p.rest)}`,
					);
				} else {
					dbg(`[osc9-keys:${address}] (plain) msg=${JSON.stringify(p.rest)}`);
				}
			} catch (_) {}
			return true;
		});
		term.parser.registerOscHandler(99, (data) => {
			const payload = String(data || "");
			console.log(`[OSC 99] lane=${address} payload=${JSON.stringify(payload)}`);
			dbg(`[osc99:${address}] ${payload}`);
			try {
				const p = parseOsc99(payload);
				dbg(
					`[osc99-keys:${address}] {${fmtOsc99Keys(p.m)}} value=${JSON.stringify(p.value)}`,
				);
			} catch (_) {}
			const semi = payload.indexOf(";");
			const meta = semi >= 0 ? payload.substring(0, semi) : payload;
			if (/\bd=1\b/.test(meta) && /\ba=focus\b/.test(meta)) {
				post({ t: "osc:notification", lane: address, code: 99 });
			}
			return true;
		});
		term.parser.registerOscHandler(777, (data) => {
			const payload = String(data || "");
			console.log(`[OSC 777] lane=${address} payload=${JSON.stringify(payload)}`);
			dbg(`[osc777:${address}] ${payload}`);
			try {
				const p = parseOsc777(payload);
				if (p.title !== null) {
					dbg(
						`[osc777-keys:${address}] title=${JSON.stringify(p.title)} body=${JSON.stringify(p.body)}`,
					);
				} else {
					dbg(
						`[osc777-keys:${address}] (non-notify form) raw=${JSON.stringify(p.body)}`,
					);
				}
			} catch (_) {}
			return true;
		});
	} catch (e) {
		console.warn(`[xterm:${address}] OSC handler registration failed:`, e);
	}

	try {
		term.onTitleChange((title) => {
			console.log(`[term-title] lane=${address} title=${JSON.stringify(title)}`);
			dbg(`[term-title:${address}] ${JSON.stringify(title)}`);
		});
	} catch (e) {
		console.warn(
			`[xterm:${address}] onTitleChange listener registration failed:`,
			e,
		);
	}
}
