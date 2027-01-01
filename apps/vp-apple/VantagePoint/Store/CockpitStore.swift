import Foundation
import Observation

/// 会話をどこまで読んでいたか。
struct ScrollMemory: Equatable {
    /// 最新に付いていく。初めて開く会話はここから始まる。
    var followsBottom = true
    /// 上へ戻って読んでいた時に、画面の一番上にあった行。
    var anchorID: String?
    /// その行の上端から、画面の上端までの距離。長い発言の途中を読んでいても、そこへ戻る。
    var anchorOffset: CGFloat = 0
    /// 覚えた時の、画面の高さと行の高さの差。行の高さが変わっていなければ、1 度で同じ位置に戻せる。
    var anchorRoom: CGFloat = 0
}

/// 履歴で差し替えた後に、読んでいた行へ戻す合図。
struct ScrollRequest: Equatable {
    let id = UUID()
    var target: ConversationTarget
    var memory: ScrollMemory
}

/// 画面の状態と操作の入口。通信は WorldSession、会話の意味は ConversationState に任せる。
@MainActor
@Observable
final class CockpitStore {
    let settings: UserSettings

    // MARK: World
    private(set) var savedAccounts: [CreoAccount] = []
    private(set) var activeAccountID: String?
    private(set) var isSigningIn = false
    private(set) var hubWorlds: [World] = []
    private(set) var savedWorlds: [World]
    var worldsError: String?
    var pendingPair: PairLink?
    /// 接続中の World。Demo では nil ではなく demo の World が入る。
    private(set) var world: World?
    private(set) var link: LinkState = .connecting

    // MARK: Lane
    private(set) var repos: [RepoInfo] = []
    private(set) var lanes: [LaneInfo] = []
    private(set) var chatAgents: [String] = []
    /// 画面に出す `#1–#8`。保存の返事を待たずに変える。
    private(set) var slots = FocusSlots()
    private(set) var selectedLaneKey: String?
    private(set) var target: ConversationTarget?

    // MARK: 会話
    private var conversations: [ConversationTarget: ConversationState] = [:]
    /// 書きかけの言葉。World を離れても、アプリが生きている間は World ごとに残す。
    private struct Unsent {
        var messages: [ConversationTarget: String] = [:]
        /// 会話 → 要求 → 質問。
        var answers: [ConversationTarget: [String: [String: AnswerDraft]]] = [:]
    }
    private var unsent: [String: Unsent] = [:]
    private(set) var scrollRequest: ScrollRequest?
    private var boards: [String: [BoardItem]] = [:]
    /// 画面の上に短く出す失敗。
    var banner: String?

    @ObservationIgnored private let secrets: any SecretStore
    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private let auth: CreoAuth
    @ObservationIgnored private let discoverWorlds: Discover
    @ObservationIgnored private let signInFlow: WebSignIn
    @ObservationIgnored private let deletion: AccountDeletionService
    /// 削除の時に別の人で認証された Creo ID。次は必ずサインインし直させる。
    @ObservationIgnored private var mismatchedDeletion: String?
    @ObservationIgnored private var session: (any WorldSession)?
    @ObservationIgnored private var pump: Task<Void, Never>?
    @ObservationIgnored private var signInTask: Task<Void, Never>?
    /// 接続を替えるたびに進める。前の World から遅れて戻った結果を捨てる。
    @ObservationIgnored private var epoch = 0
    /// 最後に頼んだ Board の取得。遅れて戻った古い結果で上書きしない。
    @ObservationIgnored private var boardRequest = 0
    /// 使う Creo ID が替わるたびに `syncAccounts` が進める。前の人の結果を、後の人の画面に出さない。
    private var account = 0
    /// 探している最中の `account`。
    private var discovering: Int?
    /// lane ごとに最後に開いた session。
    @ObservationIgnored private var lastSession: [String: Int] = [:]
    /// 今の接続で lane の状態が届いた repo。
    @ObservationIgnored private var freshRepos: Set<String> = []
    /// 最後に Mac から届いた `#1–#8`。保存に失敗した時はここへ戻す。
    @ObservationIgnored private var macSlots = FocusSlots()
    /// 今の接続で Mac の `#1–#8` を読めたか。
    @ObservationIgnored private var hasFreshPins = false
    /// 結果を待っている書き込みの数。この間に届いた `#1–#8` は、書き込む前のものかもしれない。
    @ObservationIgnored private var pendingPinWrites = 0
    @ObservationIgnored private var pinQueue: Task<Void, Never>?
    /// 接続を替えるたびに進める。同じ World への繋ぎ直しでは `epoch` が進まないので、別に数える。
    @ObservationIgnored private var pinEpoch = 0
    /// 会話ごとの読み位置。スクロールのたびに変わるので、描画には使わない。
    @ObservationIgnored private var scrolls: [ConversationTarget: ScrollMemory] = [:]
    /// 会話ごとの、再生を見張り始めた回数。
    @ObservationIgnored private var replays: [ConversationTarget: Int] = [:]
    @ObservationIgnored private let replayLimit: Duration
    /// つながるたびに進む番号と、届いたか分からない回答を送った時の番号。
    @ObservationIgnored private var connectionSerial = 0
    @ObservationIgnored private var unconfirmedSince: [ConversationTarget: Int] = [:]
    /// 会話ごとの、最後に event が届いた時刻（停止を押した時も進める）。
    @ObservationIgnored private var lastStreamEvent: [ConversationTarget: ContinuousClock.Instant] = [:]
    /// 停止を押した後、まだ応答中の会話。
    @ObservationIgnored private var stopping: Set<ConversationTarget> = []
    /// 今の応答の出力を受け取った会話。daemon は最初の出力まで phase を working にしないので、
    /// 受け取っていない間の waiting は、終わったのか、まだ黙って考えているのか分からない。
    /// 一覧の working は証拠にしない。最長 5 秒遅れるので、前の応答のものかもしれない。
    @ObservationIgnored private var sawOutput: Set<ConversationTarget> = []
    /// 静かになるのを待って、応答中のままかを見直す予約。
    @ObservationIgnored private var streamChecks: [ConversationTarget: Task<Void, Never>] = [:]
    /// phase が届いたことのある会話。まだ開いていないものも含む。phase を知らない古い daemon の「無い」を、止まった印と取り違えない。
    @ObservationIgnored private var phaseKnown: Set<ConversationTarget> = []
    @ObservationIgnored private let quietLimit: Duration
    @ObservationIgnored private let stopLimit: Duration

    static let demoWorld = World(id: "demo", name: "Demo", endpoints: [], credential: .creoID)
    private static let savedWorldsKey = "saved-worlds"

    typealias Discover = @Sendable (HostPort, String) async throws -> [World]

    init(secrets: any SecretStore = KeychainStore(), defaults: UserDefaults = .standard, auth: CreoAuth? = nil,
         deletion: AccountDeletionService? = nil, replayLimit: Duration = .seconds(10),
         quietLimit: Duration = .seconds(7), stopLimit: Duration = .seconds(2),
         discoverWorlds: @escaping Discover = { try await HubDirectory.discover(hub: $0, accessToken: $1) }) {
        self.secrets = secrets
        self.defaults = defaults
        settings = UserSettings(defaults: defaults)
        self.replayLimit = replayLimit
        self.quietLimit = quietLimit
        self.stopLimit = stopLimit
        self.auth = auth ?? CreoAuth(config: .creoID, secrets: secrets)
        self.discoverWorlds = discoverWorlds
        let signInFlow = WebSignIn()
        self.signInFlow = signInFlow
        self.deletion = deletion ?? AccountDeletionService(authorize: {
            try await signInFlow.authorizeOnce(config: .creoAccountAPI, ephemeral: $0, loginHint: $1)
        })
        savedWorlds = defaults.data(forKey: Self.savedWorldsKey).flatMap { try? JSONDecoder().decode([World].self, from: $0) } ?? []
    }

    // MARK: - 表示用

    var isSignedIn: Bool { activeAccountID != nil }
    var isDiscovering: Bool { discovering == account }
    var activeAccount: CreoAccount? { savedAccounts.first { $0.id == activeAccountID } }
    var activeAccountEmail: String? { activeAccount?.email }
    var isDemo: Bool { world?.id == Self.demoWorld.id }
    var selectedLane: LaneInfo? { lanes.first { $0.key == selectedLaneKey } }
    var conversation: ConversationState? { target.flatMap(conversation(for:)) }
    func conversation(for target: ConversationTarget) -> ConversationState? { conversations[target] }
    var boardItems: [BoardItem] { selectedLaneKey.flatMap { boards[$0] } ?? [] }
    var focusLanes: [LaneInfo?] { slots.keys.map { key in key.flatMap { k in lanes.first { $0.key == k } } } }
    var hubAddress: String { settings.hubAddress }

    /// lane は返事を待っているのに、手元にカードが無い。古い daemon は、開く前に出た要求を送り直さない。
    var isWaitingWithoutCard: Bool {
        guard let conversation, !conversation.isReplaying, conversation.openPrompts.isEmpty, conversation.codexInteractions.isEmpty,
              let session = selectedLane?.sessions.first(where: { $0.key == target?.session }) else { return false }
        return session.phase == "requesting" && !conversation.items.contains { if case .prompt(let card) = $0.kind { card.phase.isPending } else { false } }
    }

    var draft: String {
        get { target.flatMap { unsent[worldID]?.messages[$0] } ?? "" }
        set { if let target { unsent[worldID, default: Unsent()].messages[target] = newValue } }
    }

    func answerDraft(_ requestID: String, _ question: String) -> AnswerDraft {
        target.flatMap { unsent[worldID]?.answers[$0]?[requestID]?[question] } ?? AnswerDraft()
    }

    func setAnswerDraft(_ draft: AnswerDraft, _ requestID: String, _ question: String) {
        guard let target else { return }
        unsent[worldID, default: Unsent()].answers[target, default: [:]][requestID, default: [:]][question] = draft
    }

    func scrollMemory(_ target: ConversationTarget) -> ScrollMemory { scrolls[target] ?? ScrollMemory() }

    func rememberScroll(_ memory: ScrollMemory, for target: ConversationTarget) {
        // World を離れた後に、閉じていく画面から届いたものは残さない。
        guard conversations[target] != nil else { return }
        scrolls[target] = memory
    }

    private var worldID: String { world?.id ?? "" }

    var canSend: Bool {
        guard let conversation else { return false }
        return link == .online && !conversation.isStreaming && conversation.submission == nil
            && !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    // MARK: - サインインと World の発見

    func bootstrap() async {
        await syncAccounts()
        await reload()
    }

    /// `chooseAccount` は、前と違う Creo ID を選べる画面で開く。
    func signIn(chooseAccount: Bool = false) {
        guard signInTask == nil else { return }
        isSigningIn = true
        worldsError = nil
        signInTask = Task {
            await changeAccount { [signInFlow] auth in
                defer {
                    isSigningIn = false
                    signInTask = nil
                }
                try await signInFlow.run(config: .creoID, auth: auth, ephemeral: chooseAccount)
            }
        }
    }

    /// 保存済みの Creo ID へ、ブラウザを開かずに替える。
    func switchAccount(_ id: String) async {
        guard id != activeAccountID, signInTask == nil else { return }
        await changeAccount { try await $0.switchAccount(id: id) }
    }

    func signOutAccount(_ id: String) async {
        await changeAccount { try await $0.signOutAccount(id: id) }
    }

    /// 削除の申請が受け付けられた時だけ、この端末からもサインアウトする。
    func deleteAccount(_ account: CreoAccount) async throws -> AccountDeletionResult {
        let sub: String, result: AccountDeletionResult
        do {
            (sub, result) = try await deletion.delete(account, forceLogin: mismatchedDeletion == account.id)
        } catch AccountDeletionService.Failure.differentAccount {
            mismatchedDeletion = account.id
            throw AccountDeletionService.Failure.differentAccount
        }
        // 誰か分からない枠から始めた時は、認証した本人の枠が別にありうる。本人の枠を消すと、分からない枠も一緒に消える。
        await signOutAccount(savedAccounts.contains { $0.id == sub } ? sub : account.id)
        return result
    }

    /// 誰に替わるかを先に決めつけず、済んだ後の状態を見て、替わっていたら探し直す。
    private func changeAccount(_ change: (CreoAuth) async throws -> Void) async {
        let before = account
        var failure: String?
        do { try await change(auth) } catch is CancellationError {
            // 本人が認証画面を閉じただけなので、何も言わない。
        } catch {
            failure = error.localizedDescription
        }
        await syncAccounts()
        if !isSignedIn { closeCreoConnection() }
        if account != before { await reload() }
        if let failure { worldsError = failure }
    }

    /// 使う人が替わっていたら、前の人の接続と一覧を必ずここで畳む。
    /// 失効して誰もいなくなった時の接続は、理由を見せたまま止まるので残す。
    private func syncAccounts() async {
        let now = await auth.accounts
        let before = activeAccountID.map { now.promoted[$0] ?? $0 }
        (savedAccounts, activeAccountID) = (now.saved, now.activeID)
        guard before != activeAccountID else { return }
        account += 1
        hubWorlds = []
        if before != nil { worldsError = nil }
        if isSignedIn { closeCreoConnection() }
    }

    /// ペアリングの接続は人に付かないので残す。
    private func closeCreoConnection() {
        if world?.credential == .creoID, !isDemo { disconnect() }
    }

    /// World を探し直し、誰か分からないままの Creo ID があれば確かめ直す。
    func reload() async {
        await discover()
        guard savedAccounts.contains(where: { $0.email == nil }) else { return }
        await auth.resolveProfiles()
        await syncAccounts()
    }

    private func discover() async {
        guard let id = activeAccountID, !isDiscovering,
              let hub = HostPort(hubAddress, defaultPort: HubDirectory.defaultAddress.port) else { return }
        let mine = account
        discovering = mine
        defer { if discovering == mine { discovering = nil } }
        do {
            let found = try await discoverWorlds(hub, auth.accessToken(for: id))
            guard account == mine else { return }
            hubWorlds = found
            worldsError = nil
        } catch {
            // 途中で替わった人の失敗は、今の人には関係ない。
            guard account == mine, !(error is CancellationError) else { return }
            if error as? CreoAuth.Failure == .signInRequired {
                await syncAccounts()
                guard !isSignedIn else { return }
            }
            worldsError = error.localizedDescription
        }
    }

    func setHubAddress(_ text: String) -> Bool { settings.setHubAddress(text) }

    /// Demo World の中で隠した時は、一覧へ戻る。ほかの World の接続には触れない。
    func setShowDemoWorld(_ show: Bool) {
        settings.showDemoWorld = show
        if !show, isDemo { disconnect() }
    }

    // MARK: - World の追加

    func open(url: URL) {
        do { pendingPair = try PairLink(url: url) } catch {
            worldsError = "ペアリング URL を読めませんでした。Mac でもう一度作ってください。"
            if world != nil { banner = worldsError }
        }
    }

    /// リンクは誰でも作れるので、本人が確かめた後にだけ保存する。
    func confirmPair(_ link: PairLink) {
        pendingPair = nil
        let world = link.world
        do {
            try secrets.save(Data(link.credential.utf8), for: world.pairSecretKey)
            save(world)
            connect(world)
        } catch {
            worldsError = error.localizedDescription
        }
    }

    func addManual(address: String) -> Bool {
        guard let endpoint = HostPort(address) else { return false }
        let world = World(id: "manual:\(endpoint)", name: endpoint.host, endpoints: [endpoint], credential: .creoID)
        save(world)
        connect(world)
        return true
    }

    func forget(_ world: World) {
        savedWorlds.removeAll { $0.id == world.id }
        persistWorlds()
        try? secrets.remove(world.pairSecretKey)
        forgetPin(world)
    }

    func forgetPin(_ world: World) { try? secrets.remove(world.pinKey) }

    private func save(_ world: World) {
        savedWorlds.removeAll { $0.id == world.id }
        savedWorlds.append(world)
        persistWorlds()
    }

    private func persistWorlds() {
        defaults.set(try? JSONEncoder().encode(savedWorlds), forKey: Self.savedWorldsKey)
    }

    // MARK: - 接続

    func connect(_ world: World) {
        // 接続は、始めた時の Creo ID に結び付ける。切り替えた後の人の token を、この相手へ送らない。
        let auth = auth, secrets = secrets, accountID = activeAccountID
        let pin = (try? secrets.load(world.pinKey)).flatMap { $0 }.flatMap { CertFingerprint(String(decoding: $0, as: UTF8.self)) }
        begin(world, LiveWorldSession(world: world, savedPin: pin) {
            switch world.credential {
            case .creoID:
                guard let accountID else { throw CreoAuth.Failure.signInRequired }
                return try await auth.accessToken(for: accountID)
            case .pairing:
                guard let secret = try secrets.load(world.pairSecretKey) else { throw SessionError.refused("ペアリングの情報がありません。") }
                return String(decoding: secret, as: UTF8.self)
            }
        })
    }

    func openDemo(pace: Duration = .milliseconds(28)) { begin(Self.demoWorld, DemoWorldSession(pace: pace)) }

    /// 画面に出した指紋を、本人が Mac の表示と見比べて承認した。
    func trust(_ fingerprint: CertFingerprint) {
        guard let world, case .needsTrust(let shown, _) = link, shown == fingerprint else { return }
        do {
            try secrets.save(Data(fingerprint.hex.utf8), for: world.pinKey)
            connect(world)
        } catch {
            banner = error.localizedDescription
        }
    }

    func reconnect() { if let world, !isDemo { connect(world) } }

    func disconnect() {
        // 結果を待たずに離れる送信は、届いたか分からない。書いた言葉を入力欄へ戻しておく。
        for (target, state) in conversations { if let text = state.submission?.text { returnToDraft(text, target) } }
        epoch += 1
        closeSession()
        world = nil
        link = .connecting
        (repos, lanes, chatAgents, slots) = ([], [], [], FocusSlots())
        (selectedLaneKey, target, banner) = (nil, nil, nil)
        (conversations, boards, lastSession, unconfirmedSince) = ([:], [:], [:], [:])
        (macSlots, scrolls, scrollRequest) = (FocusSlots(), [:], nil)
        for check in streamChecks.values { check.cancel() }
        (lastStreamEvent, stopping, sawOutput, streamChecks, phaseKnown) = ([:], [], [], [:], [])
    }

    private func closeSession() {
        pump?.cancel()
        pump = nil
        freshRepos = []
        hasFreshPins = false
        pinEpoch += 1
        pendingPinWrites = 0
        pinQueue = nil
        slots = macSlots
        boardRequest += 1
        if let old = session { Task { await old.stop() } }
        session = nil
    }

    private func returnToDraft(_ text: String, _ target: ConversationTarget) {
        let rest = unsent[worldID]?.messages[target] ?? ""
        unsent[worldID, default: Unsent()].messages[target] = [text, rest].filter { !$0.isEmpty }.joined(separator: "\n")
    }

    func resume() { if let session { Task { await session.resume() } } }

    func begin(_ world: World, _ next: any WorldSession) {
        if self.world?.id == world.id {
            // 同じ World への繋ぎ直しでは、開いている会話も書きかけの言葉もそのまま残す。
            closeSession()
        } else {
            disconnect()
            if let saved = defaults.data(forKey: slotsKey(world)).flatMap({ try? JSONDecoder().decode(FocusSlots.self, from: $0) }) {
                (slots, macSlots) = (saved, saved)
            }
        }
        self.world = world
        link = .connecting
        banner = nil
        session = next
        let mine = epoch
        pump = Task { [weak self] in
            for await update in next.updates {
                guard let self, self.epoch == mine, !Task.isCancelled else { return }
                self.apply(update)
            }
        }
        Task { await next.start() }
        if target != nil { sendOpen(target) }
    }

    private func apply(_ update: WorldUpdate) {
        switch update {
        case .link(let state):
            link = state
            freshRepos = []
            hasFreshPins = false
            if state == .online {
                connectionSerial += 1
                // 切れる前に始まった再生は、繋ぎ直した後に履歴が届かなければ終わらない。ここから見張り直す。
                if let target, conversations[target]?.isReplaying == true { watchReplay(target) }
            }
            // 接続の途中で失効した時に、一覧へ戻るとサインインのボタンが出るようにする。
            if case .stopped = state { Task { await syncAccounts() } }
        case .repos(let list): repos = list
        case .chatAgents(let list): chatAgents = list
        case .pins(let pins):
            if pendingPinWrites == 0 { adopt(pins) }
        case .lanes(let path, let list):
            lanes = lanes.filter { $0.repoPath != path } + list
            lanes.sort { ($0.repo, $0.name == "lead" ? 0 : 1) < ($1.repo, $1.name == "lead" ? 0 : 1) }
            freshRepos.insert(path)
            for lane in list {
                for session in lane.sessions where session.phase != nil {
                    phaseKnown.insert(ConversationTarget(repoPath: path, laneKey: lane.key, session: session.key))
                }
            }
            for target in conversations.keys where target.repoPath == path {
                settlePrompts(target)
                settleStreaming(target)
            }
            settleSelection()
        case .conversation(let target, let event):
            fold(event, into: target)
            lastStreamEvent[target] = .now
            switch event["kind"]?.string {
            // 履歴で応答中になっただけでは、この turn が何か出したか分からない。
            case "replay_end", "codex_history": sawOutput.remove(target)
            case "message_chunk", "thought_chunk", "codex_message", "tool_call":
                if conversations[target]?.isReplaying == false { sawOutput.insert(target) }
            default: break
            }
            if event["kind"]?.string == "replay_end" { settlePrompts(target) }
            if event["kind"]?.string == "codex_interactions", canDecideUnconfirmed(target) {
                conversations[target]?.reopenUndeliveredCodexAnswers()
            }
            settleStreaming(target)
            if event["kind"]?.string == "turn_completed", target == self.target { Task { await refreshBoard() } }
        case .notChat(let target):
            if target == self.target { banner = "この会話は、いま Mac の Console で使われています。" }
        }
    }

    private func fold(_ event: JSONValue, into target: ConversationTarget) {
        switch event["kind"]?.string {
        case "replay_start":
            conversations[target, default: ConversationState()].apply(event)
            watchReplay(target)
        case "replay_end", "codex_history":
            swapHistory(target) { $0.apply(event) }
        default:
            conversations[target, default: ConversationState()].apply(event)
        }
    }

    /// 終わりの印が落ちると、その後の応答も裏に溜まって画面が止まる。待つのは `replayLimit` まで。
    private func watchReplay(_ target: ConversationTarget) {
        let mine = epoch, turn = replays[target, default: 0] + 1
        replays[target] = turn
        Task {
            try? await Task.sleep(for: replayLimit)
            // 切れている間や、離れた会話では、途中までの履歴より前の画面を残す。次に開けば再生し直される。
            guard epoch == mine, replays[target] == turn, link == .online, self.target == target,
                  conversations[target]?.isReplaying == true else { return }
            swapHistory(target) { $0.finishStalledReplay() }
            settlePrompts(target)
            settleStreaming(target)
        }
    }

    /// 会話を履歴で差し替え、上へ戻って読んでいたなら、同じ中身の行へ戻す。
    private func swapHistory(_ target: ConversationTarget, _ change: (inout ConversationState) -> Void) {
        let before = conversations[target] ?? ConversationState()
        change(&conversations[target, default: ConversationState()])
        guard var memory = scrolls[target], !memory.followsBottom, let anchor = memory.anchorID,
              let row = conversations[target]?.row(for: anchor, in: before) else { return }
        memory.anchorID = row.id
        if !row.isSame { memory.anchorOffset = 0 }
        scrolls[target] = memory
        scrollRequest = ScrollRequest(target: target, memory: memory)
    }

    /// 回答待ちのカードを daemon の状態と突き合わせる。今の接続で届いた lane だけを根拠にする。
    private func settlePrompts(_ target: ConversationTarget) {
        guard freshRepos.contains(target.repoPath),
              let session = lanes.first(where: { $0.key == target.laneKey })?.sessions.first(where: { $0.key == target.session }) else { return }
        conversations[target]?.settlePrompts(
            stillRequesting: session.phase == "requesting", decidesUnconfirmed: canDecideUnconfirmed(target))
    }

    private func phase(of target: ConversationTarget) -> String? {
        lanes.first { $0.key == target.laneKey }?.sessions.first { $0.key == target.session }?.phase
    }

    /// turn の終わりの event を取りこぼすと、応答中のまま送れなくなる。daemon の状態が動いておらず、event も途絶えていれば閉じる。
    /// daemon は phase の変化を 5 秒ごとにしか配らないので、`quietLimit` はそれより長くする
    /// （短いと、始まったばかりの長い tool を、古い phase を見て終わったことにしてしまう）。
    /// 一覧は変わった時しか届かないので、まだ静かでなければ、静かになる頃にもう一度見る。
    private func settleStreaming(_ target: ConversationTarget) {
        guard let conversation = conversations[target], conversation.isStreaming else {
            stopping.remove(target)
            sawOutput.remove(target)
            streamChecks.removeValue(forKey: target)?.cancel()
            return
        }
        // どちらも、終わった時にここへ戻ってくる。
        guard !conversation.isReplaying, conversation.submission == nil else { return }
        let limit = stopping.contains(target) ? stopLimit : quietLimit
        let quiet = lastStreamEvent[target].map { $0.duration(to: .now) } ?? limit
        guard quiet >= limit else {
            guard streamChecks[target] == nil else { return }
            let mine = epoch
            streamChecks[target] = Task {
                try? await Task.sleep(for: limit - quiet)
                guard !Task.isCancelled, epoch == mine else { return }
                streamChecks[target] = nil
                settleStreaming(target)
            }
            return
        }
        guard hasStopped(target) else { return }
        conversations[target]?.clearStreaming()
        stopping.remove(target)
        sawOutput.remove(target)
    }

    private func hasStopped(_ target: ConversationTarget) -> Bool {
        let phase = phase(of: target)
        // 本人が止めたなら、動いていると言われない限り終わりにする。
        if stopping.contains(target) { return phase != "working" }
        guard sawOutput.contains(target), freshRepos.contains(target.repoPath),
              lanes.contains(where: { $0.key == target.laneKey && $0.sessions.contains { $0.key == target.session } }) else { return false }
        return phase.map { $0 != "working" } ?? phaseKnown.contains(target)
    }

    /// 届いたか分からない回答は、それを送った接続より後の接続で得た状態だけで決める。
    private func canDecideUnconfirmed(_ target: ConversationTarget) -> Bool { connectionSerial > unconfirmedSince[target] ?? 0 }

    // MARK: - Lane と session

    func select(lane: LaneInfo) {
        selectedLaneKey = lane.key
        let remembered = lane.chatSessions.first { $0.key == lastSession[lane.key] }
        openTarget((remembered ?? lane.preferredChatSession).map { ConversationTarget(repoPath: lane.repoPath, laneKey: lane.key, session: $0.key) })
        Task { await refreshBoard() }
    }

    func select(session: ChatSession, in lane: LaneInfo) {
        selectedLaneKey = lane.key
        openTarget(ConversationTarget(repoPath: lane.repoPath, laneKey: lane.key, session: session.key))
    }

    func createChat(in lane: LaneInfo, agent: String?) {
        run { store, session in
            let mine = store.epoch, laneBefore = store.selectedLaneKey, targetBefore = store.target
            let key = try await session.createChat(repoPath: lane.repoPath, laneKey: lane.key, agent: agent)
            // 待つ間にほかの会話へ移っていたら、引き戻さない。
            guard store.epoch == mine, store.selectedLaneKey == laneBefore, store.target == targetBefore else { return }
            let target = ConversationTarget(repoPath: lane.repoPath, laneKey: lane.key, session: key)
            store.selectedLaneKey = lane.key
            store.openTarget(target)
            await store.refreshBoard()
        }
    }

    /// 見ている会話と同じ engine の名前。session が見つからない・agent が空なら nil（作る側の既定に任せる）。
    func agentForNextChat(after target: ConversationTarget) -> String? {
        let agent = lanes.first { $0.key == target.laneKey }?.sessions.first { $0.key == target.session }?.agent
        return agent?.isEmpty == false ? agent : nil
    }

    /// 長くなった会話の続きを、同じ lane・同じ engine の新しい Chat で始める。lane が見当たらなければ何もしない。
    func createNextChat(after target: ConversationTarget) {
        guard let lane = lanes.first(where: { $0.key == target.laneKey }) else { return }
        createChat(in: lane, agent: agentForNextChat(after: target))
    }

    func start(repo: RepoInfo) { run { _, session in try await session.startRepo(name: repo.name) } }

    // MARK: - #1–#8

    func pinSelected(at index: Int) {
        guard let lane = selectedLane else { return }
        editSlots { $0.pin(PinSlot(path: lane.repoPath, address: lane.key), at: index) }
    }

    func clearSlot(_ index: Int) { editSlots { $0.clear(index) } }

    func moveSlot(from: Int, to: Int) { editSlots { $0.move(from: from, to: to) } }

    /// 先に画面を変えてから Mac に書く。続けて変えても、最後の並びが最後に届くよう直列に並べる。
    private func editSlots(_ change: (inout FocusSlots) -> Void) {
        guard let session else { return }
        // `pins/set` は全体を書き換える。読む前に書くと、Mac の並びを手元の古い控えで消してしまう。
        guard hasFreshPins else {
            banner = "Mac の #1–#8 をまだ読めていないので、変えられません。読めないままの時は、Mac の Vantage Point を更新してください。"
            return
        }
        var next = slots
        change(&next)
        guard next != slots else { return }
        slots = next
        pendingPinWrites += 1
        let mine = pinEpoch, previous = pinQueue
        pinQueue = Task {
            await previous?.value
            guard pinEpoch == mine else { return }
            let result: Result<FocusSlots, any Error>
            do { result = .success(try await session.setPins(next)) } catch { result = .failure(error) }
            guard pinEpoch == mine else { return }
            pendingPinWrites -= 1
            if case .success(let saved) = result { macSlots = saved }
            // 後の書き込みは、この変更も含む全体を送る。画面と失敗は、最後の結果だけで決める。
            guard pendingPinWrites == 0 else { return }
            switch result {
            case .success(let saved): adopt(saved)
            case .failure(let error):
                slots = macSlots
                let why = if case SessionError.unconfirmed(let why) = error { why } else { error.localizedDescription }
                banner = "#1–#8 を Mac に保存できたか確かめられないので、前の並びに戻しました（\(why)）"
            }
        }
    }

    private func adopt(_ pins: FocusSlots) {
        (slots, macSlots, hasFreshPins) = (pins, pins, true)
        // 次につなぐ時、Mac から届くまでの間に見せる。
        guard let world, !isDemo else { return }
        defaults.set(try? JSONEncoder().encode(pins), forKey: slotsKey(world))
    }

    private func slotsKey(_ world: World) -> String { "focus-slots.v2.\(world.id)" }

    private func openTarget(_ next: ConversationTarget?) {
        guard next != target else { return }
        target = next
        banner = nil
        if let next {
            lastSession[next.laneKey] = next.session
            if conversations[next] == nil { conversations[next] = ConversationState() }
            // 再生の途中で離れていた。履歴が届き直さなくても、いつまでも裏に溜めない。
            if conversations[next]?.isReplaying == true { watchReplay(next) }
        }
        sendOpen(next)
    }

    /// 切り替えを続けて行っても、最後に選んだものが最後に届くよう直列に並べる。
    private func sendOpen(_ next: ConversationTarget?) {
        guard let session else { return }
        let previous = openQueue
        openQueue = Task {
            await previous?.value
            await session.open(next)
        }
    }
    @ObservationIgnored private var openQueue: Task<Void, Never>?

    /// まだ何も開いていない時だけ、こちらで選ぶ。開いた後は、一覧から見えなくなっても勝手に移さない
    /// （書いている途中の文が、別の会話へ送られてしまう）。
    private func settleSelection() {
        if let lane = selectedLane {
            if target == nil, !lane.chatSessions.isEmpty { select(lane: lane) }
        } else if selectedLaneKey == nil, let first = focusLanes.compactMap(\.self).first ?? lanes.first {
            select(lane: first)
        }
    }

    // MARK: - 会話の操作

    func send() {
        guard canSend, let target, let session else { return }
        let text = draft.trimmingCharacters(in: .whitespacesAndNewlines), id = UUID().uuidString.lowercased(), mine = epoch
        guard conversations[target]?.beginSubmission(id: id, text: text) == true else { return }
        unsent[worldID]?.messages[target] = nil
        Task {
            var failure: String?
            do { try await session.submit(target, prompt: text, clientID: id) } catch { failure = error.localizedDescription }
            guard epoch == mine else { return }
            conversations[target]?.finishSubmission(id: id, error: failure)
            settleStreaming(target)
            guard let failure, let failed = conversations[target]?.takeFailedSubmission() else { return }
            // 続きを書き始めていたら、その前に戻す。
            returnToDraft(failed.text, target)
            settleStreaming(target)
            if self.target == target { banner = failure }
        }
    }

    func interrupt() {
        guard let target else { return }
        // 止める相手がもう居なければ、終わりの event は来ない。結果を待たずに見直しを始める。
        stopping.insert(target)
        lastStreamEvent[target] = .now
        streamChecks.removeValue(forKey: target)?.cancel()
        settleStreaming(target)
        run { _, session in try await session.interrupt(target) }
    }

    func respond(_ requestID: String, _ decision: PromptDecision, summary: String) {
        guard let target, let session, conversations[target]?.beginResponse(requestID, summary: summary) == true else { return }
        let mine = epoch
        let approvesPlan = decision == .allow && conversations[target]?.items.contains {
            if case .prompt(let card) = $0.kind { card.requestID == requestID && card.permission?.isPlan == true } else { false }
        } == true
        Task {
            do {
                let warning = try await session.respond(target, PromptReply(requestID: requestID, decision: decision), thenMode: approvesPlan ? "default" : nil)
                guard epoch == mine else { return }
                conversations[target]?.finishResponse(requestID)
                unsent[worldID]?.answers[target]?[requestID] = nil
                if let warning { banner = "承認は届きましたが、計画モードから戻せませんでした（\(warning)）" }
            } catch SessionError.unconfirmed {
                guard epoch == mine else { return }
                conversations[target]?.suspectResponse(requestID)
                // 手元の lane の状態は、回答より前のものかもしれない。繋ぎ直した後に届く状態だけで決める。
                unconfirmedSince[target] = connectionSerial
                await session.reconnect()
            } catch {
                guard epoch == mine else { return }
                conversations[target]?.failResponse(requestID, error: error.localizedDescription)
            }
        }
    }

    func refreshBoard() async {
        guard let session, let lane = selectedLane else { return }
        boardRequest += 1
        let mine = boardRequest
        guard let items = try? await session.board(repoPath: lane.repoPath, laneName: lane.name), boardRequest == mine else { return }
        boards[lane.key] = items
    }

    /// 失敗したら画面の上に出すだけの操作。
    private func run(_ body: @escaping @MainActor (CockpitStore, any WorldSession) async throws -> Void) {
        guard let session else { return }
        let mine = epoch
        Task {
            do { try await body(self, session) } catch {
                if epoch == mine { banner = error.localizedDescription }
            }
        }
    }
}
