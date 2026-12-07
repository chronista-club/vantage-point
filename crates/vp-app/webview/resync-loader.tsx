import * as THREE from 'three'
import { animate } from 'animejs'
import { onSettled, onCleanup, createEffect, createSignal } from 'solid-js'
import { render } from '@solidjs/web'
import { activeLaneReplaying } from './chatview'

const SIZE = 50

const VERT = /* glsl */ `
  varying vec2 vUv;
  void main() {
    vUv = uv;
    gl_Position = vec4(position.xy, 0.0, 1.0);
  }
`

const FRAG = /* glsl */ `
  precision mediump float;
  varying vec2 vUv;
  uniform float uTime;
  uniform vec3 uColor;

  // flat-top 六角形の signed distance（iq）。r = 中心→辺の距離。
  float sdHexagon(vec2 p, float r) {
    const vec3 k = vec3(-0.866025404, 0.5, 0.577350269);
    p = abs(p);
    p -= 2.0 * min(dot(k.xy, p), 0.0) * k.xy;
    p -= vec2(clamp(p.x, -k.z * r, k.z * r), r);
    return length(p) * sign(p.y);
  }

  mat2 rot(float a) { float c = cos(a), s = sin(a); return mat2(c, -s, s, c); }

  const float TAU = 6.2831853;

  void main() {
    vec2 p = (vUv - 0.5) * 2.0; // [-1, 1]
    float t = uTime;
    p = rot(t * 0.35) * p; // 六角形をゆっくり回す

    float R = 0.66 + 0.03 * sin(t * 0.5); // 呼吸するサイズ（明滅は控えめ・4x 遅く）
    float d = sdHexagon(p, R);

    // 塗りつぶし六角形（くっきり境界）+ 明るい縁 = 形が一目で分かる。
    float fillMask = smoothstep(0.012, -0.012, d);  // 内部 = 1（鋭い境界）
    float rim = smoothstep(0.055, 0.0, abs(d));      // 縁だけ明るく

    // 外周を回るコメット（loading の回転）: 角度距離でフェードした明点を縁に載せる。
    float ang = atan(p.y, p.x);
    float head = mod(t * 1.25, TAU);
    float da = abs(mod(ang - head + 3.14159265, TAU) - 3.14159265);
    float comet = smoothstep(1.2, 0.0, da) * rim;

    float alpha = clamp(fillMask * 0.42 + rim * 0.55, 0.0, 1.0);
    vec3 col = mix(uColor * 0.75, uColor, rim); // 内部は少し暗く、縁は accent 全開
    col += uColor * comet * 1.5;                 // コメット先端を白飛び気味に
    gl_FragColor = vec4(col, clamp(alpha + comet * 0.6, 0.0, 1.0));
  }
`

/** accent を THREE.Color にする。oklch の var を computed color で読むと WebKit は oklab() を返し THREE.Color が解せないため、canvas 2d の 1px 描画で rgb に正規化させる。 */
function readAccent(host: HTMLElement): THREE.Color {
  const fallback = '#3b82f6'
  try {
    const probe = document.createElement('span')
    probe.style.color = `var(--color-brand-primary, ${fallback})`
    probe.style.display = 'none'
    host.appendChild(probe)
    const resolved = getComputedStyle(probe).color
    host.removeChild(probe)

    const ctx = document.createElement('canvas').getContext('2d')
    if (!ctx) return new THREE.Color(fallback)
    ctx.fillStyle = fallback // 未対応の color string は fillStyle に無視されるので、先に fallback を入れておく
    ctx.fillStyle = resolved
    ctx.fillRect(0, 0, 1, 1)
    const [r, g, b] = ctx.getImageData(0, 0, 1, 1).data
    return new THREE.Color(r / 255, g / 255, b / 255)
  } catch {
    return new THREE.Color(fallback)
  }
}

export function ResyncLoader() {
  let wrapEl!: HTMLDivElement
  let canvasEl!: HTMLCanvasElement
  let raf = 0
  let running = false
  let startMs = 0
  let renderer: THREE.WebGLRenderer | null = null
  let scene: THREE.Scene | null = null
  let camera: THREE.OrthographicCamera | null = null
  let material: THREE.ShaderMaterial | null = null

  const reduced = window.matchMedia?.('(prefers-reduced-motion: reduce)').matches ?? false
  // ref は render 時点で未代入なので classList で `!canvasEl` を読むと恒久 no-webgl になる — signal で確定させる。
  const [webglOk, setWebglOk] = createSignal(false)

  const loop = (now: number) => {
    if (!running) return
    if (material) material.uniforms.uTime.value = (now - startMs) / 1000
    renderer?.render(scene!, camera!)
    raf = requestAnimationFrame(loop)
  }

  const startLoop = () => {
    if (running || reduced || !renderer) return
    running = true
    startMs = performance.now()
    raf = requestAnimationFrame(loop)
  }
  const stopLoop = () => {
    running = false
    cancelAnimationFrame(raf)
  }

  const show = () => {
    wrapEl.style.visibility = 'visible'
    startLoop()
    if (reduced) {
      wrapEl.style.opacity = '1'
      return
    }
    animate(wrapEl, { opacity: [0, 1], scale: [0.5, 1], duration: 480, ease: 'outElastic(1, .6)' })
  }
  const hide = () => {
    if (reduced) {
      wrapEl.style.opacity = '0'
      wrapEl.style.visibility = 'hidden'
      stopLoop()
      return
    }
    animate(wrapEl, {
      opacity: 0,
      scale: 0.5,
      duration: 240,
      ease: 'inQuad',
      onComplete: () => {
        wrapEl.style.visibility = 'hidden'
        stopLoop()
      },
    })
  }

  onSettled(() => {
    wrapEl.style.opacity = '0'
    wrapEl.style.visibility = 'hidden'
    if (reduced) return

    try {
      renderer = new THREE.WebGLRenderer({ canvas: canvasEl, alpha: true, antialias: true })
      renderer.setClearColor(0x000000, 0)
      renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2))
      renderer.setSize(SIZE, SIZE, false)
      scene = new THREE.Scene()
      camera = new THREE.OrthographicCamera(-1, 1, 1, -1, 0, 1)
      material = new THREE.ShaderMaterial({
        transparent: true,
        depthTest: false,
        uniforms: {
          uTime: { value: 0 },
          uColor: { value: readAccent(wrapEl) },
        },
        vertexShader: VERT,
        fragmentShader: FRAG,
      })
      scene.add(new THREE.Mesh(new THREE.PlaneGeometry(2, 2), material))
      setWebglOk(true)
    } catch {
      renderer = null
    }
  })

  createEffect(activeLaneReplaying, active => { if (active) show(); else hide() })

  onCleanup(() => {
    stopLoop()
    material?.dispose()
    renderer?.dispose()
  })

  return (
    <div ref={wrapEl} class={["vp-resync", { 'no-webgl': reduced || !webglOk() }]} >
      <canvas ref={canvasEl} class="vp-resync-canvas" />
      <span class="vp-resync-dot" />
      <span class="vp-resync-label">再同期中</span>
    </div>
  )
}

export function mountResyncLoader(): void {
  const host = document.createElement('div')
  host.id = 'vp-resync-host'
  document.body.appendChild(host)
  render(() => <ResyncLoader />, host)
}

export const RESYNC_LOADER_CSS = /* css */ `
.vp-resync {
  position: fixed; right: 20px; top: 56px; z-index: 9990;
  width: ${SIZE}px; height: ${SIZE}px; pointer-events: none;
  display: flex; align-items: center; justify-content: center;
  transform-origin: top right; will-change: transform, opacity;
}
.vp-resync-canvas { width: ${SIZE}px; height: ${SIZE}px; display: block; }
/* reduced-motion / WebGL 不可時の fallback: accent の緩い opacity pulse（motion 最小）。 */
.vp-resync-dot { display: none; }
.vp-resync.no-webgl .vp-resync-canvas { display: none; }
.vp-resync.no-webgl .vp-resync-dot {
  display: block; width: 42px; height: 42px; border-radius: 50%;
  background: radial-gradient(circle, var(--color-accent, #3b82f6), transparent 70%);
  animation: vp-resync-pulse 1.3s ease-in-out infinite;
}
.vp-resync-label {
  position: absolute; bottom: -3px; left: 50%; transform: translateX(-50%);
  font-size: 9px; letter-spacing: 0.08em; white-space: nowrap;
  color: var(--color-text-tertiary, #8b93a7);
  font-family: var(--vp-font-mono), var(--typography-family-mono), monospace;
  text-shadow: 0 1px 3px rgba(0, 0, 0, 0.6);
}
@keyframes vp-resync-pulse {
  0%, 100% { opacity: 0.35; }
  50% { opacity: 1; }
}
`
