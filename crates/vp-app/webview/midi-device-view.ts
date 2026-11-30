import * as THREE from "three";
import { OrbitControls } from "three/addons/controls/OrbitControls.js";
import { deviceAppearance, deviceLayout, deviceGrid } from "./midi-device-layout";
import { createDeviceModel, fitDeviceCamera, type DeviceModel } from "./midi-device-scene";
import { loadGear } from "./midi-gear-loader";
import { gearLayout } from "./midi-gear";
import { createGearModel } from "./midi-gear-scene";
import type { MidiUseStatus } from "./midi-use";
import { type CameraPose, glideStep, prefersReducedMotion, samePose } from "./spatial-motion";

/**
 * ⑤ 選択の切替・「表示を整える」でカメラが新しい構図へ滑る時間。lead の handoff の task text の 400ms に
 * 従う（spec memory mem_1ChYVN1uqfTbkG5DyUgTSx の本文は 420ms — handoff が後で決めた値を正とする）。
 */
const CAMERA_GLIDE_MS = 400;

/** Static scenes only render on demand. Hiding cancels even an already queued frame. */
export function createVisibleFrame(
	draw: () => void,
	request: typeof requestAnimationFrame = requestAnimationFrame,
	cancel: typeof cancelAnimationFrame = cancelAnimationFrame,
) {
	let frame: number | undefined;
	let visible = false;
	let dirty = true;
	let disposed = false;
	const schedule = () => {
		if (disposed || !visible || !dirty || frame !== undefined) return;
		frame = request(() => {
			frame = undefined;
			if (disposed || !visible) return;
			dirty = false;
			draw();
		});
	};
	return {
		invalidate() { dirty = true; schedule(); },
		setVisible(next: boolean) {
			visible = next;
			if (!visible && frame !== undefined) { cancel(frame); frame = undefined; }
			if (visible) { dirty = true; schedule(); }
		},
		dispose() { disposed = true; if (frame !== undefined) cancel(frame); frame = undefined; },
	};
}

export interface MidiDeviceView {
	element: HTMLElement;
	update: (status: MidiUseStatus) => void;
	select: (id: string | null) => void;
	dispose: () => void;
}

export function createMidiDeviceView(onSelect: (id: string) => void): MidiDeviceView {
	const element = document.createElement("div");
	element.className = "midi-device-view";
	const viewport = document.createElement("div");
	viewport.className = "midi-device-viewport";
	viewport.setAttribute("aria-label", "MIDI 機材の 3D 表示");
	const canvas = document.createElement("canvas");
	canvas.setAttribute("aria-label", "ドラッグで回転、スクロールで拡大・縮小。機材名で選択できます");
	const labels = document.createElement("div");
	labels.className = "midi-device-labels";
	const notice = document.createElement("p");
	notice.className = "midi-device-notice";
	const toolbar = document.createElement("div");
	toolbar.className = "midi-device-toolbar";
	const help = document.createElement("span");
	help.textContent = "ドラッグで回転 · スクロールで拡大・縮小";
	const reset = document.createElement("button");
	reset.type = "button";
	reset.textContent = "表示を整える";
	toolbar.append(help, reset);
	viewport.append(canvas, labels, notice);
	element.append(viewport, toolbar);
	const scene = new THREE.Scene();
	scene.background = new THREE.Color(0x141b22);
	scene.add(new THREE.HemisphereLight(0xd8e8ff, 0x444039, 2.3));
	const key = new THREE.DirectionalLight(0xffffff, 3);
	key.position.set(-6, 12, 8);
	scene.add(key);
	const fleet = new THREE.Group();
	scene.add(fleet);
	const camera = new THREE.PerspectiveCamera(42, 1, 0.1, 1000);
	const bounds = new THREE.Box3();
	const models = new Map<string, { model: DeviceModel; label: HTMLButtonElement; anchor: THREE.Vector3; depth: number; width: number; profile: string; attempted: boolean }>();
	let renderer: THREE.WebGLRenderer | undefined;
	let controls: OrbitControls | undefined;
	let signature = "";
	let selected: string | null = null;
	let status: MidiUseStatus = {};
	let fitNeeded = true;
	// ⑤ 次の fit を「滑らせる」か（select / reset の user 操作だけが立てる）。初回・resize・model の読み込みは
	// 従来どおり即時 — 最初の表示が遠くから飛んでくる違和感を出さない
	let glideNext = false;
	let hasFitted = false;
	let flight: { from: CameraPose; to: CameraPose; start: number; minDistance: number; maxDistance: number } | undefined;
	let disposed = false;
	let loading = false;
	let failed = false;
	let contextLost = false;
	let intersecting = true;
	let width = 0;
	let height = 0;
	const events = new AbortController();
	const raycaster = new THREE.Raycaster();
	const point = new THREE.Vector2();
	const projected = new THREE.Vector3();
	const arrange = () => {
		const { columns, rows } = deviceGrid(selected === null ? models.size : 1, width / height || 1);
		fleet.clear();
		const visible = [...models.entries()].filter(([id]) => selected === null || selected === id).map(([, item]) => item);
		const stepX = Math.max(1, ...visible.map((item) => item.width)) + 0.9;
		const stepZ = Math.max(1, ...visible.map((item) => item.depth)) + 1;
		let index = 0;
		for (const [id, { model, label, anchor, depth }] of models) {
			label.hidden = selected !== null && selected !== id;
			if (label.hidden) continue;
			fleet.add(model.group);
			model.group.position.set((index % columns - (columns - 1) / 2) * stepX, 0, (Math.floor(index / columns) - (rows - 1) / 2) * stepZ);
			anchor.copy(model.group.position).add(new THREE.Vector3(0, 0, depth / 2 + 0.42));
			index++;
		}
	};

	const poseNow = (): CameraPose | undefined => controls && {
		position: { x: camera.position.x, y: camera.position.y, z: camera.position.z },
		target: { x: controls.target.x, y: controls.target.y, z: controls.target.z },
	};
	const applyPose = (pose: CameraPose) => {
		camera.position.set(pose.position.x, pose.position.y, pose.position.z);
		controls?.target.set(pose.target.x, pose.target.y, pose.target.z);
		camera.lookAt(pose.target.x, pose.target.y, pose.target.z);
		camera.updateMatrixWorld();
	};
	const fit = () => {
		const glide = glideNext && hasFitted && !prefersReducedMotion();
		glideNext = false;
		const from = glide ? poseNow() : undefined;
		bounds.setFromObject(fleet);
		if (bounds.isEmpty()) bounds.set(new THREE.Vector3(-1, 0, -1), new THREE.Vector3(1, 1, 1));
		const result = fitDeviceCamera(camera, bounds);
		if (controls) {
			controls.target.copy(result.target);
			controls.minDistance = Math.max(1, result.distance * 0.25);
			controls.maxDistance = result.distance * 3;
			controls.update();
		}
		flight = undefined;
		const to = poseNow();
		if (from && to && !samePose(from, to)) {
			// 終点は fitDeviceCamera が決めた構図。カメラは出発点へ戻し、描画のたびに終点へ寄せる。
			// far は出発点の遠さも収める（遠くから寄る時に途中で機材が切れない）
			const startDistance = Math.hypot(from.position.x - from.target.x, from.position.y - from.target.y, from.position.z - from.target.z);
			camera.far = Math.max(camera.far, startDistance * 20);
			camera.updateProjectionMatrix();
			flight = {
				from, to, start: performance.now(),
				minDistance: controls?.minDistance ?? 0,
				maxDistance: controls?.maxDistance ?? Number.POSITIVE_INFINITY,
			};
			// 補間中は出発点の遠さも距離の範囲に含める — 途中で user が掴んだ時、OrbitControls が新しい構図の
			// 範囲（終点の 0.25〜3 倍）へ距離を引き戻して跳ばないように。着地で終点の範囲に戻す
			if (controls) {
				controls.minDistance = Math.min(controls.minDistance, startDistance);
				controls.maxDistance = Math.max(controls.maxDistance, startDistance);
			}
			applyPose(from);
		}
		hasFitted = true;
		fitNeeded = false;
	};
	/**
	 * 補間の 1 コマを当てる。着地したら距離の範囲を終点のものに戻し、OrbitControls を終点に同期して終える。
	 * 途中のコマで `controls.update()` を呼ばないのは、update が距離・極角の制約で位置を補正し、補間の
	 * 軌道を曲げるため（位置は glideStep の値をそのまま当て、OrbitControls は着地で 1 回だけ追いつかせる）。
	 * ⚠️ この結線（select / reset だけが滑る・着地で RAF が止まる）は test が無い — view は WebGLRenderer が
	 * 無いと failed 経路に落ちるので happy-dom では動かせない。純関数（glideStep）だけを spatial-motion.test.ts が固定する。
	 */
	const stepFlight = () => {
		if (!flight) return;
		const step = glideStep(flight.from, flight.to, performance.now() - flight.start, CAMERA_GLIDE_MS);
		applyPose(step);
		if (step.done) {
			if (controls) {
				controls.minDistance = flight.minDistance;
				controls.maxDistance = flight.maxDistance;
			}
			flight = undefined;
			controls?.update();
		}
	};
	const isVisible = () => !disposed && !failed && !contextLost && intersecting &&
		!document.hidden && element.isConnected && viewport.getClientRects().length > 0 &&
		viewport.clientWidth > 0 && viewport.clientHeight > 0 && getComputedStyle(viewport).visibility !== "hidden";
	const queue = createVisibleFrame(() => {
		// Check again: a pane can be hidden between an observer callback and the frame.
		if (!isVisible()) return;
		if (!renderer) {
			try {
				renderer = new THREE.WebGLRenderer({ canvas, antialias: true, powerPreference: "low-power" });
				renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2));
				controls = new OrbitControls(camera, canvas);
				controls.enablePan = false;
				controls.enableDamping = false;
				controls.maxPolarAngle = Math.PI * 0.48;
				controls.minPolarAngle = Math.PI * 0.08;
				controls.addEventListener("change", queue.invalidate);
				// user が掴んだら補間をやめる（指の操作と自動の動きを取り合わない）。広げた距離の範囲は次の fit まで
				// そのまま — 戻すと掴んだ位置が範囲の外になり、OrbitControls が引き戻して跳ぶ
				controls.addEventListener("start", () => { flight = undefined; });
			} catch {
				failed = true;
				notice.textContent = "3D 表示を利用できません。下の一覧から機材を確認できます。";
				labels.hidden = true;
				reset.disabled = true;
				queue.setVisible(false);
				return;
			}
		}
		const nextWidth = viewport.clientWidth;
		const nextHeight = viewport.clientHeight;
		if (width !== nextWidth || height !== nextHeight) {
			width = nextWidth;
			height = nextHeight;
			renderer.setSize(width, height, false);
			camera.aspect = width / height;
			arrange();
			fitNeeded = true;
		}
		loadNext();
		if (fitNeeded) fit();
		stepFlight();
		renderer.render(scene, camera);
		for (const [id, { label, anchor }] of models) {
			projected.copy(anchor).project(camera);
			label.hidden = (selected !== null && selected !== id) || projected.z < -1 || projected.z > 1;
			label.style.left = `${(projected.x * 0.5 + 0.5) * width}px`;
			label.style.top = `${(-projected.y * 0.5 + 0.5) * height}px`;
		}
		// 補間中だけ次の frame を頼む。着地すれば頼まない = 静止時は RAF が止まり GPU は 0 に戻る。
		// 隠れている間は createVisibleFrame が frame を出さない（見えたら続きから — 期限切れなら着地）
		if (flight) queue.invalidate();
	});
	// One model at a time, only from a visible frame. Hidden tabs never initiate I/O.
	const loadNext = () => {
		if (loading || !isVisible()) return;
		const next = [...models.entries()].find(([id, item]) => !item.attempted && (selected === null || id === selected));
		if (!next) return;
		const [id, item] = next;
		item.attempted = true;
		loading = true;
		void loadGear(item.profile).then((asset) => {
			if (!asset || disposed || models.get(id) !== item) return;
			const model = createGearModel(id, asset.root, asset.metadata);
			const layout = gearLayout(asset.metadata);
			if (!model || !layout) return;
			item.model.dispose();
			item.model = model;
			item.depth = layout.depth;
			item.width = layout.width;
			arrange();
			fitNeeded = true;
			appearance();
		}).catch(() => { /* Keep the existing schematic on any decoding/model error. */ }).finally(() => {
			loading = false;
			if (!disposed) queue.invalidate();
		});
	};
	const visibility = () => queue.setVisible(isVisible());
	// VP keeps hidden panes at full size; Resize/IntersectionObserver alone cannot
	// detect visibility:hidden -> visible. Observe ancestors only, never label styles.
	const attributes = new MutationObserver(visibility);
	let observingAncestors = false;
	const resize = new ResizeObserver(visibility);
	resize.observe(viewport);
	const intersection = new IntersectionObserver((entries) => {
		intersecting = entries[0]?.isIntersecting ?? false;
		visibility();
	});
	intersection.observe(viewport);
	document.addEventListener("visibilitychange", visibility, { signal: events.signal });
	canvas.addEventListener("webglcontextlost", (event) => {
		event.preventDefault();
		contextLost = true;
		notice.textContent = "3D 表示を復旧しています。下の一覧は引き続き使えます。";
		labels.hidden = true;
		visibility();
	}, { signal: events.signal });
	canvas.addEventListener("webglcontextrestored", () => {
		contextLost = false;
		notice.textContent = models.size ? "" : "機材が登録されるとここに表示されます";
		labels.hidden = false;
		visibility();
	}, { signal: events.signal });
	reset.onclick = () => { fitNeeded = true; glideNext = true; queue.invalidate(); };
	let down: { id: number; x: number; y: number; moved: boolean } | null = null;
	canvas.addEventListener("pointerdown", (event) => {
		if (event.button === 0 && event.isPrimary) down = { id: event.pointerId, x: event.clientX, y: event.clientY, moved: false };
	}, { signal: events.signal });
	canvas.addEventListener("pointermove", (event) => {
		if (down && Math.hypot(event.clientX - down.x, event.clientY - down.y) > 5) down.moved = true;
	}, { signal: events.signal });
	canvas.addEventListener("pointercancel", () => { down = null; }, { signal: events.signal });
	canvas.addEventListener("pointerup", (event) => {
		const click = down;
		down = null;
		if (!click || click.id !== event.pointerId || click.moved || !isVisible()) return;
		const rect = canvas.getBoundingClientRect();
		point.set((event.clientX - rect.left) / rect.width * 2 - 1, -(event.clientY - rect.top) / rect.height * 2 + 1);
		raycaster.setFromCamera(point, camera);
		let object: THREE.Object3D | null | undefined = raycaster.intersectObject(fleet, true)[0]?.object;
		while (object && !object.userData.deviceId) object = object.parent;
		if (object?.userData.deviceId) onSelect(object.userData.deviceId);
	}, { signal: events.signal });
	const appearance = () => {
		for (const device of status.snapshot?.gears ?? []) {
			const item = models.get(device.gear_id);
			if (!item) continue;
			item.model.setAppearance(deviceAppearance(device, status), selected === device.gear_id);
			item.label.textContent = device.name;
			item.label.setAttribute("aria-pressed", String(selected === device.gear_id));
		}
		queue.invalidate();
	};
	return {
		element,
		update(next) {
			if (!observingAncestors && element.isConnected) {
				for (let ancestor: HTMLElement | null = viewport; ancestor; ancestor = ancestor.parentElement) {
					attributes.observe(ancestor, { attributes: true, attributeFilter: ["style", "class", "hidden"] });
				}
				observingAncestors = true;
			}
			status = next;
			const devices = status.snapshot?.gears ?? [];
			const nextSignature = JSON.stringify(devices.map((d) => [d.gear_id, d.profile_id]));
			if (signature !== nextSignature) {
				signature = nextSignature;
				for (const { model } of models.values()) model.dispose();
				models.clear();
				fleet.clear();
				labels.replaceChildren();
				devices.forEach((device) => {
					const model = createDeviceModel(device.gear_id, device.profile_id);
					fleet.add(model.group);
					const label = document.createElement("button");
					label.type = "button";
					label.onclick = () => onSelect(device.gear_id);
					labels.append(label);
					const anchor = new THREE.Vector3();
					models.set(device.gear_id, { model, label, anchor, depth: deviceLayout(device.profile_id).depth, width: deviceLayout(device.profile_id).width, profile: device.profile_id, attempted: false });
				});
				arrange();
				fitNeeded = true;
			}
			if (!failed && !contextLost) notice.textContent = devices.length ? "" : "機材が登録されるとここに表示されます";
			appearance();
			visibility();
		},
		select(id) {
			const next = id !== null && models.has(id) ? id : null;
			if (selected !== next) {
				selected = next;
				arrange();
				fitNeeded = true;
				glideNext = true;
			}
			appearance();
		},
		dispose() {
			disposed = true;
			queue.dispose();
			resize.disconnect();
			intersection.disconnect();
			attributes.disconnect();
			events.abort();
			controls?.dispose();
			for (const { model } of models.values()) model.dispose();
			models.clear();
			renderer?.dispose();
			scene.clear();
		},
	};
}
