declare module '*.css' {
  const css: string
  export default css
}

// main bundle が expose し sidebar bundle が呼ぶ bundle 間 API。
// ⚠️ bundle 評価前は undefined なので、呼び手は optional chain で no-op に倒すこと。
interface Window {
  vpCodePane?: {
    toggle(): void
    openFor(address: string): void
  }
}
