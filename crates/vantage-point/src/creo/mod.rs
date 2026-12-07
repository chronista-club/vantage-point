//! creo との境界 — creo-memories の REST client。
//!
//! [`client`] は **creo-memories の REST client**（doc 57 Phase 3）。ACTIONS を daemon が
//! 引いて `/api/health` で vp-app へ流す。webview は外部 HTTP を叩かない。
//! ACTIONS の API 型（`actions_api.rs`）は `client` の子 module として読み込まれる。

pub mod client;
