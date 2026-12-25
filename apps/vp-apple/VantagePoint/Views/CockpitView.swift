import CreoUI
import SwiftUI

struct CockpitView: View {
    @Binding var showsSettings: Bool
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme
    @State private var showsBoard = false
    @State private var showsRepos = false

    var body: some View {
        VStack(spacing: 0) {
            header
            FocusRail(showsRepos: $showsRepos)
            if let lane = store.selectedLane { LaneTitleBar(lane: lane) } else if let key = store.selectedLaneKey {
                Text("\(key) は、いま見つかりません").creoText(.bodyHelper).foregroundStyle(theme.textTertiary)
                    .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading).padding(.horizontal, CreoUITokens.spacingM)
            }
            Divider().overlay(theme.surfaceBorderSubtle)
            LinkNotice()
            if let target = store.target {
                ChatTimeline(target: target, memory: store.scrollMemory(target)).id(target)
                ComposerView()
            } else {
                empty
            }
        }
        .background(theme.surfaceBgBase)
        .foregroundStyle(theme.textPrimary)
        .sheet(isPresented: $showsBoard) { BoardSheet() }
        .sheet(isPresented: $showsRepos) { LanePicker() }
    }

    private var header: some View {
        HStack {
            Button { store.disconnect() } label: {
                HStack(spacing: 6) {
                    Circle().fill(store.link == .online ? theme.semanticSuccess : theme.semanticWarning).frame(width: 8, height: 8)
                    Text(store.world?.name ?? "").creoText(.bodyHelper).lineLimit(1)
                    Image(systemName: "chevron.down").font(.caption2)
                }
                .padding(.horizontal, 12).frame(minHeight: 44)
                .background(theme.surfaceSurface, in: .capsule)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Machine \(store.world?.name ?? "")。タップで一覧へ")
            Spacer()
            Button { showsBoard = true } label: {
                Label("Board (\(store.boardItems.count))", systemImage: "list.clipboard")
                    .creoText(.bodyHelper).padding(.horizontal, 12).frame(minHeight: 44)
                    .background(theme.surfaceSurface, in: .capsule)
            }
            .buttonStyle(.plain)
            .disabled(store.selectedLane == nil)
            .accessibilityIdentifier("open-board")
            Button { showsSettings = true } label: {
                Image(systemName: "gearshape").frame(width: 44, height: 44)
                    .background(theme.surfaceSurface, in: .circle).contentShape(.circle)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("設定")
            .accessibilityIdentifier("open-settings")
        }
        .padding(.horizontal, CreoUITokens.spacingS).padding(.top, CreoUITokens.spacingXs)
    }

    @ViewBuilder private var empty: some View {
        if let lane = store.selectedLane {
            ContentUnavailableView {
                Label("この lane に Chat がありません", systemImage: "bubble.left.and.bubble.right")
            } description: {
                Text("Console だけで動いています。新しい Chat を作ると、ここから話せます。")
            } actions: {
                NewChatMenu(lane: lane).buttonStyle(.borderedProminent)
            }
        } else if store.link == .online, !store.repos.isEmpty, !store.repos.contains(where: \.isRunning) {
            ContentUnavailableView {
                Label("動いている repo がありません", systemImage: "moon.zzz")
            } actions: {
                Button("repo を選ぶ") { showsRepos = true }.buttonStyle(.borderedProminent)
            }
        } else {
            Spacer()
            if store.link == .online || store.link == .connecting { ProgressView() }
            Spacer()
        }
    }
}

/// 接続の状態と、直前の操作の失敗。
private struct LinkNotice: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: CreoUITokens.spacingS) {
            switch store.link {
            case .online: EmptyView()
            case .connecting: Text("接続しています…").creoText(.bodyHelper)
            case .retrying(let why): Text("つなぎ直しています（\(why)）").creoText(.bodyHelper)
            case .stopped(let why):
                Text(why).creoText(.bodyHelper)
                CreoButton("もう一度つなぐ", variant: .secondary) { store.reconnect() }
            case .needsTrust(let fingerprint, let endpoint):
                Text("初めてつなぐ Mac です").creoText(.bodyEmphasis)
                Text("Mac で `vp remote status` を実行し、cert_sha256 が下と同じか確かめてください。違う時は続けないでください。").creoText(.bodyHelper)
                Text(endpoint.description).creoText(.bodyCaption)
                FingerprintText(fingerprint: fingerprint)
                HStack {
                    CreoButton("同じなので、つなぐ") { store.trust(fingerprint) }
                    CreoButton("やめる", variant: .ghost) { store.disconnect() }
                }
            }
            if let banner = store.banner {
                HStack(alignment: .top) {
                    Text(banner).creoText(.bodyHelper)
                    Spacer()
                    Button("閉じる", systemImage: "xmark") { store.banner = nil }.labelStyle(.iconOnly).frame(minWidth: 44, minHeight: 32)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(store.link == .online && store.banner == nil ? 0 : 12)
        .background(theme.semanticWarningSubtle)
    }
}

private struct FocusRail: View {
    @Binding var showsRepos: Bool
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme

    var body: some View {
        HStack(spacing: 6) {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(Array(store.focusLanes.enumerated()), id: \.offset) { index, lane in
                        if let lane { chip(index, lane) } else if store.slots.keys[index] != nil { missingChip(index) }
                    }
                }
                .padding(.leading, CreoUITokens.spacingS)
            }
            // チップが 8 枚あっても親指が届くよう、流れの外に置く。
            Button { showsRepos = true } label: {
                Text("+ Repo").creoText(.bodyHelper).padding(.horizontal, 12).frame(minHeight: 44).overlay(Capsule().stroke(theme.surfaceBorder))
            }
            .buttonStyle(.plain)
            .accessibilityLabel("ほかの repo と lane を選ぶ")
            .padding(.trailing, CreoUITokens.spacingS)
        }
        .padding(.vertical, 6)
    }

    /// 置いた lane が見当たらない枠。repo が止まっているか、まだ起動していない。
    private func missingChip(_ index: Int) -> some View {
        Menu { slotActions(index) } label: {
            Text("#\(index + 1) —").font(.caption.monospacedDigit()).padding(.horizontal, 12).frame(minHeight: 44)
                .foregroundStyle(theme.textDisabled).overlay(Capsule().stroke(theme.surfaceBorderSubtle))
        }
        .accessibilityLabel("\(index + 1) 番の lane は、いま見つかりません")
    }

    @ViewBuilder private func slotActions(_ index: Int) -> some View {
        Button("いまの lane をここに置く", systemImage: "pin") { store.pinSelected(at: index) }
        if index > 0 { Button("左へ", systemImage: "arrow.left") { store.moveSlot(from: index, to: index - 1) } }
        if index < FocusSlots.count - 1 { Button("右へ", systemImage: "arrow.right") { store.moveSlot(from: index, to: index + 1) } }
        Button("この枠を空ける", systemImage: "xmark") { store.clearSlot(index) }
    }

    private func chip(_ index: Int, _ lane: LaneInfo) -> some View {
        let isSelected = lane.key == store.selectedLaneKey
        return Button { store.select(lane: lane) } label: {
            HStack(spacing: 5) {
                Text("#\(index + 1)").font(.caption.monospacedDigit().bold())
                Text(lane.displayName).creoText(.bodyHelper).lineLimit(1).frame(maxWidth: 130)
                if lane.isWorking { Image(systemName: "ellipsis").symbolEffect(.pulse) }
            }
            .padding(.horizontal, 12).frame(minHeight: 44)
            .foregroundStyle(lane.needsYou ? theme.semanticWarningText : isSelected ? theme.brandPrimary : theme.textSecondary)
            .background(lane.needsYou ? theme.semanticWarningSubtle : isSelected ? theme.brandPrimarySubtle : theme.surfaceSurface, in: .capsule)
            .overlay(Capsule().stroke(isSelected ? theme.brandPrimary : lane.needsYou ? theme.semanticWarning : .clear, lineWidth: 1.5))
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(index + 1) 番、\(lane.repo) \(lane.name)\(lane.needsYou ? "、あなたの返事待ち" : "")")
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .contextMenu { slotActions(index) }
    }
}

private struct LaneTitleBar: View {
    let lane: LaneInfo
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme

    private var current: ChatSession? { lane.sessions.first { $0.key == store.target?.session } }

    var body: some View {
        HStack {
            Menu {
                ForEach(lane.chatSessions) { session in
                    Button { store.select(session: session, in: lane) } label: {
                        Label("#\(session.key) \(session.agent)\(session.title.map { " — \($0)" } ?? "")", systemImage: session.key == store.target?.session ? "checkmark" : "bubble.left")
                    }
                }
                Divider()
                NewChatMenu(lane: lane)
                // 空の枠はレールに出ないので、置く操作はここから。
                Menu("#1–#8 に置く", systemImage: "pin") {
                    ForEach(Array(store.slots.keys.enumerated()), id: \.offset) { index, key in
                        Button { store.pinSelected(at: index) } label: {
                            let name = key.map { key in store.focusLanes[index]?.displayName ?? key } ?? "空き"
                            if key == lane.key { Label("#\(index + 1) \(name)", systemImage: "checkmark") } else { Text("#\(index + 1) \(name)") }
                        }
                    }
                }
            } label: {
                HStack(spacing: 4) {
                    Text("\(lane.repo)\(lane.name == "lead" ? "" : "/\(lane.name)")").creoText(.bodyEmphasis).lineLimit(1)
                    if let target = store.target {
                        Text("· #\(target.session) \(current?.agent ?? "")").creoText(.bodyHelper).foregroundStyle(theme.textSecondary).lineLimit(1)
                    }
                    Image(systemName: "chevron.down").font(.caption2).foregroundStyle(theme.textTertiary)
                }.frame(minHeight: 44)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("lane-menu")
            Spacer()
            if let percent = store.conversation?.contextPercent {
                Text("\(percent)%").font(.footnote.monospacedDigit())
                    .foregroundStyle(percent >= 80 ? theme.semanticWarning : theme.textTertiary)
                    .accessibilityLabel("Context \(percent) パーセント")
            }
        }
        .padding(.horizontal, CreoUITokens.spacingM)
    }
}

struct NewChatMenu: View {
    let lane: LaneInfo
    @Environment(CockpitStore.self) private var store

    var body: some View {
        Menu("新規 Chat", systemImage: "plus") {
            Button("この lane の既定") { store.createChat(in: lane, agent: nil) }
            ForEach(store.chatAgents, id: \.self) { agent in Button(agent) { store.createChat(in: lane, agent: agent) } }
        }
    }
}

private struct LanePicker: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @Environment(\.creoTheme) private var theme
    @State private var search = ""

    private func lanes(of repo: RepoInfo) -> [LaneInfo] {
        store.lanes.filter { $0.repoPath == repo.path && (search.isEmpty || repo.name.localizedCaseInsensitiveContains(search) || $0.name.localizedCaseInsensitiveContains(search)) }
    }

    var body: some View {
        NavigationStack {
            List {
                if let lane = store.selectedLane, store.chatAgents.contains("bokka") {
                    Button("Bokka と話す（\(lane.repo)）", systemImage: "figure.hiking") {
                        if let existing = lane.chatSessions.first(where: { $0.agent == "bokka" }) { store.select(session: existing, in: lane) }
                        else { store.createChat(in: lane, agent: "bokka") }
                        dismiss()
                    }
                }
                ForEach(store.repos) { repo in
                    let lanes = lanes(of: repo)
                    if repo.isRunning, !lanes.isEmpty {
                        Section(repo.name) {
                            ForEach(lanes) { lane in
                                Button {
                                    store.select(lane: lane)
                                    dismiss()
                                } label: {
                                    HStack {
                                        Text(lane.name)
                                        Spacer()
                                        if lane.needsYou { CreoBadge("返事待ち", variant: .warning, size: .s) }
                                        Text(lane.agent).foregroundStyle(theme.textTertiary)
                                    }
                                }
                            }
                        }
                    }
                }
                let stopped = store.repos.filter { !$0.isRunning && (search.isEmpty || $0.name.localizedCaseInsensitiveContains(search)) }
                if !stopped.isEmpty {
                    Section("止まっている repo") {
                        ForEach(stopped) { repo in
                            HStack {
                                Text(repo.name).foregroundStyle(theme.textSecondary)
                                Spacer()
                                Button("起動") {
                                    store.start(repo: repo)
                                    dismiss()
                                }
                            }
                        }
                    }
                }
            }
            .searchable(text: $search, prompt: "repo や lane の名前")
            .navigationTitle("Repo と lane")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("閉じる") { dismiss() } }
        }
        .presentationDetents([.medium, .large])
    }
}
