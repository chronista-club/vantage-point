// input は uncontrolled（value= を渡さない）: creo-ui の CUOutliner は打鍵ごとに行を作り直し focus / caret / IME 変換が飛ぶ。
// model → DOM は値が食い違う時だけ書き、IME 変換中は触らない。
import { Show, createEffect, createSignal } from "solid-js";
import { CreoIcon } from "@chronista-club/creo-ui-icons-web";
import { copyText } from "../../../clipboard";
import { isImeKeystroke } from "../../../ime";
import {
	type ActionItem,
	actKeyIntent,
	isLocalId,
	remainingOf,
	titleOf,
} from "./model";
import { beginEditing, endEditing } from "./store";

const CREO_MEMORY_BASE = "https://app.creo-memories.in/m/";

export function focusActionRow(id: string): void {
	queueMicrotask(() => {
		const el = document.querySelector<HTMLTextAreaElement>(
			`[data-vp-act-row="${CSS.escape(id)}"] .vp-act-text`,
		);
		if (!el) {
			console.warn(`[actions] focus 先の行が見つからない: ${id}`);
			return;
		}
		el.focus();
		const pos = el.value.length;
		el.setSelectionRange(pos, pos);
	});
}

// height:auto を挟むのは縮む方向にも追従させるため（scrollHeight は現在の height を下回らない）。
function autoSize(el: HTMLTextAreaElement, open: boolean): void {
	el.style.whiteSpace = open ? "pre-wrap" : "nowrap";
	if (!open) {
		el.style.height = "";
		el.scrollLeft = 0;
		return;
	}
	el.style.height = "auto";
	el.style.height = `${el.scrollHeight}px`;
}

export interface ActionRowProps {
	item: ActionItem;
	atlasName?: string;
	onText(text: string): void;
	onToggleDone(): void;
	onRemove(): void;
	onAbandon(): void;
	onMove(dir: -1 | 1): void;
	onFocusSibling(dir: -1 | 1): void;
}

export function ActionRow(props: ActionRowProps) {
	let el!: HTMLTextAreaElement;
	let composing = false;

	createEffect(() => props.item.text, text => {
		if (!composing && el.value !== text) {
			el.value = text;
			autoSize(el, document.activeElement === el);
		}
	});

	const insertNewline = (t: HTMLTextAreaElement) => {
		const at = t.selectionStart ?? t.value.length;
		const end = t.selectionEnd ?? at;
		t.value = `${t.value.slice(0, at)}\n${t.value.slice(end)}`;
		t.setSelectionRange(at + 1, at + 1);
		autoSize(t, true);
		props.onText(t.value);
	};

	const onKeyDown = (
		e: KeyboardEvent & { currentTarget: HTMLTextAreaElement },
	) => {
		if (props.item.locked) return;
		const t = e.currentTarget;
		const isMac = navigator.platform.toUpperCase().includes("MAC");
		const intent = actKeyIntent(
			{
				key: e.key,
				metaKey: e.metaKey,
				ctrlKey: e.ctrlKey,
				altKey: e.altKey,
				shiftKey: e.shiftKey,
				empty: t.value === "",
				atStart: t.selectionStart === 0,
				atEnd: t.selectionStart === t.value.length,
				// 自前の composing フラグだけでは WKWebView で素通りする（compositionend が keydown より先に来る）。
				composing: composing || isImeKeystroke(e),
			},
			isMac,
		);
		if (intent === null) return;
		e.preventDefault();
		switch (intent) {
			case "newline":
				insertNewline(t);
				break;
			case "remove":
				if (!(props.item.atlas_id && isLocalId(props.item.id))) props.onRemove();
				break;
			case "move-up":
				props.onMove(-1);
				break;
			case "move-down":
				props.onMove(1);
				break;
			case "focus-prev":
				props.onFocusSibling(-1);
				break;
			case "focus-next":
				props.onFocusSibling(1);
				break;
			case "commit":
				t.blur();
				break;
		}
	};

	const remaining = () => remainingOf(props.item);

	const [copied, setCopied] = createSignal(false);
	let copiedTimer: number | undefined;
	const copy = () => {
		const text = props.item.text.trim();
		if (text === "") return;
		copyText(text);
		flashCopied();
	};

	const permalink = () => (isLocalId(props.item.id) ? null : `${CREO_MEMORY_BASE}${props.item.id}`);
	const copyUrl = () => {
		const url = permalink();
		if (!url) return;
		copyText(url);
		flashCopied();
	};

	function flashCopied(): void {
		setCopied(true);
		if (copiedTimer) clearTimeout(copiedTimer);
		copiedTimer = window.setTimeout(() => setCopied(false), 900);
	}

	return (
		<div
			class="vp-act-row"
			data-vp-act-row={props.item.id}
			data-done={props.item.done ? "" : undefined}
		>
			<Show when={props.atlasName}><span class="vp-act-atlas">{props.atlasName}</span></Show>
			<button
				type="button"
				class="vp-act-check"
				disabled={props.item.locked || (!!props.item.atlas_id && props.item.kind !== "todo")}
				role="checkbox"
				aria-checked={String(props.item.done ?? false) as 'true' | 'false'}
				title={props.item.done ? "未完了に戻す（⌘Enter）" : "完了にする（⌘Enter）"}
				onClick={() => props.onToggleDone()}
			/>

			<textarea
				ref={el}
				readonly={props.item.locked}
				class="vp-act-text"
				rows={1}
				placeholder="やること"
				title={titleOf(props.item) || undefined}
				onInput={(e) => {
					autoSize(e.currentTarget, true);
					props.onText(e.currentTarget.value);
				}}
				onFocus={(e) => {
					autoSize(e.currentTarget, true);
					// 編集中の行は daemon push から守る（往復前の古い値で上書きさせない）。
					beginEditing(props.item.id);
				}}
				onBlur={(e) => {
					autoSize(e.currentTarget, false);
					if (e.currentTarget.value.trim() === "") props.onAbandon();
					endEditing(props.item.id);
				}}
				onCompositionStart={() => {
					composing = true;
				}}
				onCompositionEnd={(e) => {
					composing = false;
					// 変換確定分は onInput が来ないブラウザがあるので、ここで拾い直す。
					autoSize(e.currentTarget, true);
					props.onText(e.currentTarget.value);
				}}
				onKeyDown={onKeyDown}
			/>

			<Show when={remaining() !== null}>
				<span class="vp-act-remain" title="未完のチェック">
					{remaining()}
				</span>
			</Show>

			<button
				type="button"
				class={["vp-act-copy", { copied: copied() }]}

				title="コピー — 区切りがついたら貼る"
				onClick={copy}
			>
				<CreoIcon name={copied() ? "ph:check" : "ph:copy"} size={9} />
			</button>

			<Show when={permalink() !== null}>
				<button
					type="button"
					class="vp-act-link"
					title="URL をコピー — creo の memory を指す"
					onClick={copyUrl}
				>
					<CreoIcon name="ph:link" size={9} />
				</button>
			</Show>

			<button
				type="button"
				class="vp-act-del"
				disabled={props.item.locked || (!!props.item.atlas_id && isLocalId(props.item.id))}
				title={isLocalId(props.item.id) ? "保存結果の確認後に削除できます" : "削除 — creo の memory ごと消える"}
				onClick={() => props.onRemove()}
			>
				<CreoIcon name="ph:x" size={9} />
			</button>
		</div>
	);
}
