/**
 * ShellRail — 左 edge の Rail 列 + peek（doc 87 §2 / §8 slice 1）。creo-ui の `CURail`（0.31.0〜）を
 * VP に繋ぐ薄い wrapper。
 *
 * ## 経緯
 *
 * creo-ui 0.30.0 の `CURail` は VP の左 edge を表せなかった（peek 幅 240px 固定 / slim を表せない /
 * 列に registry の icon しか置けない）ので、slice 1 では同じ DOM 契約の仮実装を置いた（doc 87 §8.1）。
 * 足りなかった口が 0.31.0 に入ったので本物に差し替えた。契約は `ShellRail.dom.test.ts` が固定している。
 *
 * ## この wrapper が VP 側で持つもの
 *
 * - **click → rail id**: `CURail` の `onNavigate` は rail の route を渡す。VP の rail click は「選択中の
 *   rail を押したら peek を畳む」toggle を含むので、route から rail id を引いて `onSelect` に渡し、
 *   遷移そのものは呼び手（`route-store.ts` の `clickRail`）が決める
 * - **peek を全 rail 分 mount したまま**（`keepPeeksMounted`）: rail を行き来しても名簿の AddSub form の
 *   開閉と入力・`n` directive の登録・PAUSED の開閉・一覧の scroll 位置が消えない
 * - **peek の幅** = VP の保存値（`--vp-peek-w`、`shell-layout.ts` が書く）を `peekWidth` に渡す。
 *   `#sidebar-root` は中身（列 + peek）の幅になるので、幅の動き（slim ⇄ full の transition）は
 *   creo-ui の peek の 1 か所だけが持つ
 * - **drag 中**（`body.shell-resizing`、main bundle の `shell-layout.ts` が付ける）は `resizing` で
 *   peek の transition を止める — 止めないと境界の drag に幅が遅れて付いてくる
 */
import { createEffect, createSignal, onSettled, type Component } from 'solid-js'
import type { JSX } from '@solidjs/web'
import { CURail, type RailDef, selectRailId } from "@chronista-club/creo-ui/shells";
import { deckDirection } from "../../spatial-motion";

interface ShellRailProps {
	/** app 供給の registry（PL-3 — primitive は rail を hardcode しない）。 */
	registry: readonly RailDef[];
	/** 今の pseudo-route（PL-4: 選択の唯一の SSOT）。 */
	pathname: string;
	/** peek を開いているか（full = true / slim = false）。 */
	peekOpen: boolean;
	/** icon click。選択を変えるのは呼び手（route の持ち主）— ここは rail id を渡すだけ。 */
	onSelect: (railId: string) => void;
	/** 列の中央 slot（slim の repo badge 列）。 */
	columnCenter?: JSX.Element;
	/** 列の下端 slot（下起点の rail の直上 — slim の daemon dot）。 */
	columnBottom?: JSX.Element;
	/** peek の下端 slot（どの rail を選んでも同じ位置に残る帯 — machine 帯）。 */
	peekFooter?: JSX.Element;
}

/**
 * 境界を drag している間か。drag の状態は別 bundle（main bundle の `shell-layout.ts`）が持ち、
 * body の class（`shell-resizing`）でしか見えないので、class の変化を見張って signal にする。
 */
function useShellResizing(): () => boolean {
	const [resizing, setResizing] = createSignal(false);
	onSettled(() => {
		const sync = () => setResizing(document.body.classList.contains("shell-resizing"));
		sync();
		const observer = new MutationObserver(sync);
		observer.observe(document.body, { attributes: true, attributeFilter: ["class"] });
		return () => observer.disconnect();
	});
	return resizing;
}

/**
 * ② 3 相 Depth-Deck: rail を移った向き（order が増える = down / 減る = up）を leftEdge の region に
 * `data-deck-dir` で書く。peek の section が現れる時の keyframe の向きを CSS がこれで選ぶ。
 *
 * ⚠️ CURail を `<div>` で包まない — `#sidebar-root > [data-region="leftEdge"]` の直下 selector と DOM 契約
 * （`ShellRail.dom.test.ts`）が崩れる。region は CURail が描くので、描いた後に探して属性だけ書く。
 * 最初の表示（前の rail が無い）と同じ rail の中の移動では書かない。route が rail に当たらない間は
 * 「前の rail」を覚えたままにする。
 */
function useDeckDirection(props: { registry: readonly RailDef[]; pathname: string }): void {
	let lastOrder: number | undefined;
	createEffect(
		() => {
			const id = selectRailId(props.pathname, props.registry as RailDef[]);
			return props.registry.find((r) => r.id === id)?.order;
		},
		(order) => {
			const dir = deckDirection(lastOrder, order);
			if (order !== undefined) lastOrder = order;
			if (!dir) return;
			const region = document.querySelector<HTMLElement>('#sidebar-root [data-region="leftEdge"]');
			if (region) region.dataset.deckDir = dir;
		},
	);
}

export const ShellRail: Component<ShellRailProps> = (props) => {
	const resizing = useShellResizing();
	useDeckDirection(props);
	const railIdOf = (route: string) => props.registry.find((r) => r.route === route)?.id;
	return (
		<CURail
			registry={props.registry}
			pathname={props.pathname}
			onNavigate={(route) => {
				const id = railIdOf(route);
				if (id) props.onSelect(id);
			}}
			peekOpen={props.peekOpen}
			keepPeeksMounted
			peekWidth="var(--vp-peek-w, 280px)"
			resizing={resizing()}
			columnCenter={props.columnCenter}
			columnBottom={props.columnBottom}
			peekFooter={props.peekFooter}
		/>
	);
};

/**
 * Rail の VP 上書き（`SHELL_CSS` に連結される。creo-ui の shells の CSS は `sidebar.tsx` が先に入れる）。
 *
 * creo-ui の class は CSS module の hash 名なので、**属性セレクタ**（`[data-region]` /
 * `nav[aria-label="Rail"]` / `button[data-rail]` / `[data-expanded]`）で当て、`#sidebar-root` で
 * 詳細度を上げて上書きする。色は Light Grid（`--lg-*` / `--sb-*`）。
 */
export const SHELL_RAIL_CSS = `
/* .vp-sidebar-shell（flex 列）の中で残りの高さを埋める（上にエラー帯が出ても溢れない）。
   creo-ui の既定は height:100% で、エラー帯の分だけ下に溢れる。 */
#sidebar-root [data-region="leftEdge"]{height:auto;flex:1 1 0;min-height:0;}
/* 列 = 起点の帯。幅 48px は creo-ui の既定のまま（border を含めて 48px にする）。 */
#sidebar-root nav[aria-label="Rail"]{box-sizing:border-box;padding:8px 0;background:transparent;
  border-right-color:var(--lg-hairline,#12222b);}
#sidebar-root nav[aria-label="Rail"] > div{gap:6px;}
#sidebar-root nav[aria-label="Rail"] > .anchor-center{padding:4px 0;}
#sidebar-root button[data-rail]{position:relative;width:36px;height:36px;flex:none;
  border:1px solid transparent;border-radius:8px;background:transparent;color:var(--lg-mute,#5C7A85);
  transition:background .12s ease,color .12s ease,border-color .12s ease;}
#sidebar-root button[data-rail]:hover{color:var(--lg-hot,#EAFBFF);background:var(--lg-veil-3);}
/* 選択中の rail は選択行と同じ面の色・輪郭色で示す — 光らせない（光 = 注意は needs-you の専有）。 */
#sidebar-root button[data-rail][aria-current="page"]{color:var(--lg-hot,#EAFBFF);
  background:var(--sb-selection-bg);border-color:var(--sb-selection-border);}
#sidebar-root button[data-rail]:focus-visible{outline:1px solid var(--sb-selection-border);outline-offset:1px;}
/* rail icon の用事 dot（Lanes = input 待ちの lane が在る）— slim badge の awaiting と同じ語彙。 */
.vp-rail-flag{position:absolute;top:3px;right:3px;width:7px;height:7px;border-radius:50%;
  background:var(--sb-conn-hitl,#FF4A2D);}
/* peek の面は Light Grid の地（void）のまま。右端の縦境界線は header〜MachineStrip 下端まで
   スッと通る控えめな 1px 実線（--lg-hairline を基調に --sb-selection-border を 25% だけ混ぜ、
   void とメイン背景 #151c27 の境でも沈みすぎず選択枠より静かに収まる色調）。
   .vp-sidebar-shell ではなく peek（[data-expanded="true"]）側に置くことで、slim（data-expanded="false"）
   時に Rail 列の border-right（--lg-hairline）と二重線・色干渉を起こさない。 */
#sidebar-root [data-region="leftEdge"] > [data-expanded]{background:transparent;}
#sidebar-root [data-region="leftEdge"] > [data-expanded="true"]{box-sizing:border-box;
  border-right:1px solid var(--lg-hairline,#12222b);
  border-right-color:color-mix(in srgb,var(--sb-selection-border) 25%,var(--lg-hairline,#12222b));}
/* ② 3D の動き（spec mem_1ChYVN1uqfTbkG5DyUgTSx）。
   ⚠️ 静止中は transform / perspective を何も残さない — どちらも position:fixed の子孫の containing block を
   作る。今の peek の中に fixed の popup は無い（ContextMenu は Shell 直下、AtlasPicker は body へ portal）が、
   置かれた途端に region の原点ぶんずれる罠を残さない。だから奥行きは region の perspective でなく、
   1 回きりの keyframe の transform の perspective() に入れる。
   Origami Hinge: peek が開いた瞬間（data-expanded が true になった時。開いたまま起動した時の mount も含む）に
   左端の蝶番から起き上がる。
   creo-ui の width の transition には触れない。slim の間は中身が unmount されるので、閉じる側は幅だけ。 */
#sidebar-root [data-region="leftEdge"] > [data-expanded="true"]{transform-origin:left center;
  animation:vp-peek-hinge var(--motion-duration-normal, 240ms) cubic-bezier(.2,.8,.2,1);}
@keyframes vp-peek-hinge{
  from{opacity:0;transform:perspective(900px) rotateY(calc(var(--vp-rail-hinge-deg) * -1)) translateZ(-8px);}
  to{opacity:1;transform:perspective(900px) rotateY(0deg) translateZ(0);}}
/* ⚠️ 境界の drag 中（body.shell-resizing / data-resizing）に hinge を animation:none で止めない — 1 回きりの
   keyframe は、none が外れた瞬間に頭から鳴り直す（左右どちらの境界を離しても peek が消えて戻る）。
   hinge は data-expanded が true になった時だけ鳴り、width の transition とは独立なので drag と干渉しない。 */
/* 3 相 Depth-Deck: 選んだ rail の peek（section[data-peek]）が奥から手前へせり出す。下の rail へ移る時は
   下から、上の rail へ戻る時は上から。machine 帯（peek の最下端の footer）は section でないので動かない。 */
#sidebar-root [data-region="leftEdge"][data-deck-dir="down"] > [data-expanded="true"] > [data-peek]:not([hidden]){
  animation:vp-peek-deck-down 220ms cubic-bezier(.2,.8,.2,1);}
#sidebar-root [data-region="leftEdge"][data-deck-dir="up"] > [data-expanded="true"] > [data-peek]:not([hidden]){
  animation:vp-peek-deck-up 220ms cubic-bezier(.2,.8,.2,1);}
@keyframes vp-peek-deck-down{
  from{opacity:.25;transform:perspective(900px) translate3d(0,14px,-22px) scale(.98);}
  to{opacity:1;transform:perspective(900px) translate3d(0,0,0) scale(1);}}
@keyframes vp-peek-deck-up{
  from{opacity:.25;transform:perspective(900px) translate3d(0,-14px,-22px) scale(.98);}
  to{opacity:1;transform:perspective(900px) translate3d(0,0,0) scale(1);}}
@media (prefers-reduced-motion:reduce){
  #sidebar-root [data-region="leftEdge"] > [data-expanded],
  #sidebar-root [data-region="leftEdge"] > [data-expanded] > [data-peek]{animation:none !important;}}
`;
