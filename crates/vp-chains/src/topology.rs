//! 鎖の輪（phase = 閉じた輪 / Bracket）をどう繋ぐか — `club-nostos` と合意した純粋ルーティング核。
//!
//! `nostos-graph`（club-nostos ADR-0014 予定）と 1:1 で差し替えられる形にしてある:
//! data（[`Route`] / [`Cursor`] / [`Checkpoint`] / [`TopologyNode`] / [`Topology`]）と、
//! calculation（[`Topology::step`]）だけ。`dyn` も closure も持たない。
//!
//! 1 つの輪の結末（[`nostos::Outcome`]）を [`Voyage::RoundTrip`] で受け取り、次の輪を決める:
//!
//! ```text
//! Done(v)    ─ done = Next(t) ─▶ Next { t の 1 周目 }        done = Exit ─▶ Halted(Done(v))
//! Reborn(v)  ─ round < ceiling ─▶ Next { 同じ輪の round + 1 }（螺旋の次の周）
//!            ─ round ≥ ceiling ─▶ Halted(Reborn(Checkpoint))（サーキットブレーカー: 上限で一時停止）
//! Failed(v)  ─ failed = Next(t) ─▶ Next { t の 1 周目 }（リカバリの輪）  それ以外 ─▶ Halted(Failed(v))
//! OneWay(v)  ─────────────────────▶ Halted(OneWay(v))（還らない。鎖の外へ発したもの）
//! ```
//!
//! 上限は輪の静的な `max_rounds` ではなく [`Cursor::ceiling`] と比べる。一時停止から
//! [`Checkpoint::resume`] で延長した輪が、延長後の最初の周で即座に再停止しないため。

use std::num::NonZeroU32;

use nostos::{Outcome, Voyage};

/// 輪の番号（`phases` の index と一致する）。
pub type NodeId = usize;

/// `on_done` / `on_failed` で「鎖をここで終える」を表す予約語。
pub const EXIT: &str = "exit";

/// 輪を抜けた先。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Next(NodeId),
    Exit,
}

/// いまどの輪の何周目にいるか。`round` は 1 始まり。`ceiling` が `None` なら周の上限なし。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub node: NodeId,
    pub round: u32,
    pub ceiling: Option<u32>,
}

/// 上限で止まった螺旋の続きの位置と、次の周へ渡す値。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint<V> {
    pub cursor: Cursor,
    pub value: V,
}

impl<V> Checkpoint<V> {
    /// `extra_rounds` 周ぶん上限を延ばして、次の周の位置を返す。
    ///
    /// `max_rounds = 3` で 3 周目に止まった輪を 3 周延ばすと `round = 4, ceiling = 6`。
    /// 上限は延ばした `ceiling` と比べるので、4 周目で即座に止まり直さない。
    #[must_use]
    pub fn resume(self, extra_rounds: NonZeroU32) -> (Cursor, V) {
        (
            Cursor {
                node: self.cursor.node,
                round: self.cursor.round.saturating_add(1),
                ceiling: self
                    .cursor
                    .ceiling
                    .map(|c| c.saturating_add(extra_rounds.get())),
            },
            self.value,
        )
    }
}

/// 1 つの輪の繋ぎ方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopologyNode {
    /// 完了した時の行き先。`None` は繋ぎ忘れ（[`TopologyError::DanglingDone`]）。
    pub done: Option<Route>,
    /// 失敗した時の行き先（リカバリの輪）。`None` は鎖全体の失敗。
    pub failed: Option<Route>,
    /// 1 回の突入で回ってよい周の数。`None` は上限なし。
    pub max_rounds: Option<NonZeroU32>,
}

/// 輪の繋ぎ方の表（検証済み: すべての `Route::Next` は実在する輪を指す）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topology {
    nodes: Vec<TopologyNode>,
}

/// 次の一手。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition<V> {
    /// `cursor` の輪を `input` で回す。
    Next { cursor: Cursor, input: V },
    /// 鎖が止まった。`RoundTrip(Reborn(_))` は終わりではなく一時停止（[`Checkpoint::resume`] で続く）。
    Halted(Voyage<V, Checkpoint<V>, V>),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TopologyError {
    #[error("輪が 1 つも無い")]
    Empty,
    #[error("輪 {0} は無い")]
    UnknownNode(NodeId),
    #[error("輪 {0} の完了の行き先が無い")]
    DanglingDone(NodeId),
    #[error("輪 {from} の {edge} の行き先 '{target}' は無い（phase の id か \"exit\"）")]
    UnknownTarget {
        from: NodeId,
        edge: &'static str,
        target: String,
    },
}

/// phase の定義から読む繋ぎ方（[`Topology::from_phases`] の入力）。
#[derive(Debug, Clone, Copy)]
pub struct PhaseLinks<'a> {
    pub id: &'a str,
    pub on_done: Option<&'a str>,
    pub on_failed: Option<&'a str>,
    pub max_rounds: u32,
}

impl Topology {
    /// 表を検証して作る（行き先が範囲外なら [`TopologyError::UnknownNode`]）。
    ///
    /// 前へ戻る行き先（ループ・リカバリ）も許す。無限に回らないための総 step 数の上限は、
    /// 鎖を回す側（worker の [`crate::worker::MAX_TOTAL_STEPS`]）が持つ。
    pub fn new(nodes: Vec<TopologyNode>) -> Result<Self, TopologyError> {
        if nodes.is_empty() {
            return Err(TopologyError::Empty);
        }
        let len = nodes.len();
        for n in &nodes {
            for route in [n.done, n.failed].into_iter().flatten() {
                if let Route::Next(t) = route
                    && t >= len
                {
                    return Err(TopologyError::UnknownNode(t));
                }
            }
        }
        Ok(Self { nodes })
    }

    /// phase の並びから作る。`on_done` 省略は次の phase（末尾なら [`Route::Exit`]）、
    /// `on_failed` 省略は鎖全体の失敗。`"exit"` は [`Route::Exit`]。
    pub fn from_phases<'a>(
        phases: impl IntoIterator<Item = PhaseLinks<'a>>,
    ) -> Result<Self, TopologyError> {
        let phases: Vec<PhaseLinks<'a>> = phases.into_iter().collect();
        let resolve = |from: NodeId, edge: &'static str, target: &str| -> Result<Route, _> {
            if target == EXIT {
                return Ok(Route::Exit);
            }
            phases
                .iter()
                .position(|p| p.id == target)
                .map(Route::Next)
                .ok_or_else(|| TopologyError::UnknownTarget {
                    from,
                    edge,
                    target: target.to_string(),
                })
        };
        let mut nodes = Vec::with_capacity(phases.len());
        for (i, p) in phases.iter().enumerate() {
            let done = match p.on_done {
                Some(t) => resolve(i, "on_done", t)?,
                None if i + 1 < phases.len() => Route::Next(i + 1),
                None => Route::Exit,
            };
            let failed = p
                .on_failed
                .map(|t| resolve(i, "on_failed", t))
                .transpose()?;
            nodes.push(TopologyNode {
                done: Some(done),
                failed,
                max_rounds: NonZeroU32::new(p.max_rounds),
            });
        }
        Self::new(nodes)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    #[must_use]
    pub fn node(&self, id: NodeId) -> Option<&TopologyNode> {
        self.nodes.get(id)
    }

    /// 輪に初めて入る時の位置（1 周目、上限はその輪の `max_rounds`）。
    #[must_use]
    pub fn enter_cursor(&self, node: NodeId) -> Cursor {
        Cursor {
            node,
            round: 1,
            ceiling: self
                .nodes
                .get(node)
                .and_then(|n| n.max_rounds)
                .map(NonZeroU32::get),
        }
    }

    /// 輪の結末から次の一手を決める（calculation）。
    pub fn step<V>(
        &self,
        cursor: Cursor,
        voyage: Voyage<V, V, V>,
    ) -> Result<Transition<V>, TopologyError> {
        let node = self
            .nodes
            .get(cursor.node)
            .ok_or(TopologyError::UnknownNode(cursor.node))?;
        let outcome = match voyage {
            Voyage::OneWay(v) => return Ok(Transition::Halted(Voyage::OneWay(v))),
            Voyage::RoundTrip(o) => o,
        };
        Ok(match outcome {
            Outcome::Done(v) => match node.done {
                Some(Route::Next(t)) => Transition::Next {
                    cursor: self.enter_cursor(t),
                    input: v,
                },
                Some(Route::Exit) => Transition::Halted(Voyage::RoundTrip(Outcome::Done(v))),
                None => return Err(TopologyError::DanglingDone(cursor.node)),
            },
            Outcome::Reborn(v) => {
                if cursor.ceiling.is_some_and(|c| cursor.round >= c) {
                    Transition::Halted(Voyage::RoundTrip(Outcome::Reborn(Checkpoint {
                        cursor,
                        value: v,
                    })))
                } else {
                    Transition::Next {
                        cursor: Cursor {
                            round: cursor.round.saturating_add(1),
                            ..cursor
                        },
                        input: v,
                    }
                }
            }
            Outcome::Failed(v) => match node.failed {
                Some(Route::Next(t)) => Transition::Next {
                    cursor: self.enter_cursor(t),
                    input: v,
                },
                Some(Route::Exit) | None => {
                    Transition::Halted(Voyage::RoundTrip(Outcome::Failed(v)))
                }
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nz(n: u32) -> Option<NonZeroU32> {
        NonZeroU32::new(n)
    }

    /// 0 → 1 → exit。1 は 3 周まで、失敗したら 2（リカバリ）へ。2 は完了で exit。
    fn topo() -> Topology {
        Topology::new(vec![
            TopologyNode {
                done: Some(Route::Next(1)),
                failed: None,
                max_rounds: nz(1),
            },
            TopologyNode {
                done: Some(Route::Exit),
                failed: Some(Route::Next(2)),
                max_rounds: nz(3),
            },
            TopologyNode {
                done: Some(Route::Exit),
                failed: Some(Route::Exit),
                max_rounds: None,
            },
        ])
        .unwrap()
    }

    fn rt<V>(o: Outcome<V, V, V>) -> Voyage<V, V, V> {
        Voyage::RoundTrip(o)
    }

    #[test]
    fn done_routes_to_the_next_ring_or_exits() {
        let t = topo();
        let at0 = t.enter_cursor(0);
        assert_eq!(
            at0,
            Cursor {
                node: 0,
                round: 1,
                ceiling: Some(1)
            }
        );
        assert_eq!(
            t.step(at0, rt(Outcome::Done("a"))).unwrap(),
            Transition::Next {
                cursor: Cursor {
                    node: 1,
                    round: 1,
                    ceiling: Some(3)
                },
                input: "a"
            }
        );
        assert_eq!(
            t.step(t.enter_cursor(1), rt(Outcome::Done("b"))).unwrap(),
            Transition::Halted(Voyage::RoundTrip(Outcome::Done("b")))
        );
        let dangling = Topology::new(vec![TopologyNode {
            done: None,
            failed: None,
            max_rounds: None,
        }])
        .unwrap();
        assert_eq!(
            dangling.step(dangling.enter_cursor(0), rt(Outcome::Done(()))),
            Err(TopologyError::DanglingDone(0))
        );
    }

    #[test]
    fn reborn_spirals_then_breaks_at_the_ceiling_and_resume_extends_it() {
        let t = topo();
        let mut c = t.enter_cursor(1);
        // 1 → 2 → 3 周目まで同じ輪を回る（螺旋）
        for want in [2, 3] {
            match t.step(c, rt(Outcome::Reborn(want))).unwrap() {
                Transition::Next { cursor, input } => {
                    assert_eq!(cursor.node, 1);
                    assert_eq!(cursor.round, want as u32);
                    assert_eq!(cursor.ceiling, Some(3));
                    assert_eq!(input, want);
                    c = cursor;
                }
                other => panic!("{other:?}"),
            }
        }
        // 3 周目の Reborn は 4 周目を作らずに一時停止する
        let halted = t.step(c, rt(Outcome::Reborn(99))).unwrap();
        let Transition::Halted(Voyage::RoundTrip(Outcome::Reborn(cp))) = halted else {
            panic!("{halted:?}");
        };
        assert_eq!(
            cp,
            Checkpoint {
                cursor: Cursor {
                    node: 1,
                    round: 3,
                    ceiling: Some(3)
                },
                value: 99
            }
        );
        // 3 周延ばすと round 4 / ceiling 6。4 周目の Reborn では止まらない
        let (resumed, v) = cp.resume(NonZeroU32::new(3).unwrap());
        assert_eq!(
            resumed,
            Cursor {
                node: 1,
                round: 4,
                ceiling: Some(6)
            }
        );
        assert_eq!(v, 99);
        assert!(matches!(
            t.step(resumed, rt(Outcome::Reborn(0))).unwrap(),
            Transition::Next {
                cursor: Cursor {
                    round: 5,
                    ceiling: Some(6),
                    ..
                },
                ..
            }
        ));
        // 上限の無い輪は止まらない
        let free = Cursor {
            node: 2,
            round: u32::MAX - 1,
            ceiling: None,
        };
        assert!(matches!(
            t.step(free, rt(Outcome::Reborn(0))).unwrap(),
            Transition::Next { cursor: Cursor { round: r, .. }, .. } if r == u32::MAX
        ));
    }

    #[test]
    fn failed_routes_to_recovery_or_halts() {
        let t = topo();
        assert_eq!(
            t.step(t.enter_cursor(1), rt(Outcome::Failed("e"))).unwrap(),
            Transition::Next {
                cursor: t.enter_cursor(2),
                input: "e"
            }
        );
        // failed = None / Exit は鎖全体の失敗
        for node in [0, 2] {
            assert_eq!(
                t.step(t.enter_cursor(node), rt(Outcome::Failed("x")))
                    .unwrap(),
                Transition::Halted(Voyage::RoundTrip(Outcome::Failed("x")))
            );
        }
    }

    #[test]
    fn one_way_halts_and_unknown_nodes_are_errors() {
        let t = topo();
        assert_eq!(
            t.step(t.enter_cursor(0), Voyage::OneWay(7)).unwrap(),
            Transition::Halted(Voyage::OneWay(7))
        );
        assert_eq!(
            t.step(t.enter_cursor(9), rt(Outcome::Done(()))),
            Err(TopologyError::UnknownNode(9))
        );
        assert_eq!(
            Topology::new(vec![TopologyNode {
                done: Some(Route::Next(1)),
                failed: None,
                max_rounds: None
            }]),
            Err(TopologyError::UnknownNode(1))
        );
        assert_eq!(Topology::new(vec![]), Err(TopologyError::Empty));
    }

    #[test]
    fn from_phases_defaults_to_the_straight_line_and_resolves_ids() {
        let p = |id, on_done, on_failed, max_rounds| PhaseLinks {
            id,
            on_done,
            on_failed,
            max_rounds,
        };
        let straight =
            Topology::from_phases([p("a", None, None, 1), p("b", None, None, 1)]).unwrap();
        assert_eq!(straight.node(0).unwrap().done, Some(Route::Next(1)));
        assert_eq!(straight.node(1).unwrap().done, Some(Route::Exit));
        assert_eq!(straight.node(0).unwrap().failed, None);
        assert_eq!(straight.enter_cursor(0).ceiling, Some(1));

        let routed = Topology::from_phases([
            p("build", Some("exit"), Some("fix"), 3),
            p("fix", Some("build"), Some(EXIT), 1),
        ])
        .unwrap();
        assert_eq!(routed.node(0).unwrap().done, Some(Route::Exit));
        assert_eq!(routed.node(0).unwrap().failed, Some(Route::Next(1)));
        assert_eq!(routed.node(1).unwrap().done, Some(Route::Next(0)));
        assert_eq!(routed.node(1).unwrap().failed, Some(Route::Exit));
        assert_eq!(routed.enter_cursor(0).ceiling, Some(3));

        assert_eq!(
            Topology::from_phases([p("a", Some("nope"), None, 1)]),
            Err(TopologyError::UnknownTarget {
                from: 0,
                edge: "on_done",
                target: "nope".into()
            })
        );
        assert!(Topology::from_phases([p("a", None, Some("zzz"), 1)]).is_err());
    }
}
