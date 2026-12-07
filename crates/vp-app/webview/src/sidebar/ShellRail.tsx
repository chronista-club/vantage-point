/** creo-ui CURail を VP に繋ぐ wrapper。peek は全 rail 分 mount したまま（rail 移動で form 入力・scroll 位置を失わない）。
 drag 中（body.shell-resizing）は peek の transition を止める — 止めないと境界の drag に幅が遅れて付いてくる。 */
import { createEffect, createSignal, onSettled, type Component } from 'solid-js'
import type { JSX } from '@solidjs/web'
import { CURail, type RailDef, selectRailId } from "@chronista-club/creo-ui/shells";
import { deckDirection } from "../../spatial-motion";

interface ShellRailProps {
	registry: readonly RailDef[];
	pathname: string;
	peekOpen: boolean;
	onSelect: (railId: string) => void;
	columnCenter?: JSX.Element;
	columnBottom?: JSX.Element;
	peekFooter?: JSX.Element;
}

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

// CURail を <div> で包まない: `#sidebar-root > [data-region="leftEdge"]` の直下 selector と DOM 契約が崩れる。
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

// creo-ui の class は CSS module の hash 名なので、属性セレクタ + #sidebar-root の詳細度で上書きする。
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
