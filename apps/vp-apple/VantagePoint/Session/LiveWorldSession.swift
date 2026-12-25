import Foundation
import UnisonClient

/// Mac の daemon との接続。切断か、生存確認の失敗で、その接続の購読を全部畳んで繋ぎ直す。
/// 接続が生きたまま 1 つの購読だけが終わった時は、その購読だけを張り直す。
actor LiveWorldSession: WorldSession {
    /// 繋ぎ直しても結果が変わらない失敗。
    private enum Halt: Error { case stop(String), askTrust(CertFingerprint, HostPort) }

    nonisolated let updates: AsyncStream<WorldUpdate>
    private let sink: AsyncStream<WorldUpdate>.Continuation
    private let world: World
    private let savedPin: CertFingerprint?
    private let credential: @Sendable () async throws -> String

    private var supervisor: Task<Void, Never>?
    private var backoffSleep: Task<Void, Never>?
    private var connection: Connection?
    private var reauthentication: Task<Void, any Error>?
    /// 今の接続で最後に知らせた `#1–#8`。nil なら、次に読めた時に必ず知らせる。
    private var knownPins: FocusSlots?
    /// 書き込みの始まりと終わりで進む。その間に読んだ古い並びを捨てる。
    private var pinSerial = 0
    private var target: ConversationTarget?
    private var conversation: Task<Void, Never>?
    /// 今の gui channel で event を受け取ったか。
    private var heard = false
    /// 購読が済んだ gui channel。submit などもここへ送る（vp-app と同じ）。
    private var gui: (target: ConversationTarget, channel: StreamChannel<GuiChannel>)?

    init(world: World, savedPin: CertFingerprint?, credential: @escaping @Sendable () async throws -> String) {
        self.world = world
        self.savedPin = savedPin
        self.credential = credential
        (updates, sink) = AsyncStream.makeStream()
    }

    // MARK: - 接続

    func start() {
        guard supervisor == nil else { return }
        supervisor = Task { await supervise() }
    }

    func stop() async {
        supervisor?.cancel()
        backoffSleep?.cancel()
        await closeConversation()
        await connection?.disconnect()
        connection = nil
        sink.finish()
    }

    func resume() async {
        backoffSleep?.cancel()
        guard let connection else { return }
        if (try? await rpc(connection, channel: "daemon-control", "ping", [:], timeout: .seconds(3))) == nil {
            await connection.disconnect()
        }
    }

    func reconnect() async { await connection?.disconnect() }

    private func supervise() async {
        var backoff: Duration = .milliseconds(500)
        sink.yield(.link(.connecting))
        while !Task.isCancelled {
            var reason = "切断されました"
            do {
                let conn = try await connect()
                guard !Task.isCancelled else { return await conn.disconnect() }
                connection = conn
                backoff = .milliseconds(500)
                sink.yield(.link(.online))
                startConversation()
                await serve(conn)
                connection = nil
                await closeConversation()
                await conn.disconnect()
            } catch Halt.stop(let why) {
                sink.yield(.link(.stopped(why)))
                return
            } catch Halt.askTrust(let fingerprint, let endpoint) {
                sink.yield(.link(.needsTrust(fingerprint, endpoint)))
                return
            } catch let error as UnisonError {
                reason = error.shortText
            } catch {
                reason = error.localizedDescription
            }
            guard !Task.isCancelled else { return }
            sink.yield(.link(.retrying(reason)))
            let sleep = Task { [backoff] in _ = try? await Task.sleep(for: backoff) }
            backoffSleep = sleep
            await sleep.value
            backoff = min(backoff * 2, .seconds(16))
        }
    }

    /// 候補を順に試す。最後の失敗を理由として返す。
    private func connect() async throws -> Connection {
        var last: any Error = UnisonError.notConnected
        for endpoint in world.endpoints {
            do { return try await connect(to: endpoint) } catch let error as Halt { throw error } catch {
                try Task.checkCancellation()
                last = error
            }
        }
        throw last
    }

    private func connect(to endpoint: HostPort) async throws -> Connection {
        #if targetEnvironment(simulator)
        // Simulator の loopback は Mac 自身。daemon は loopback に認証を求めないので、credential も送らない。
        if endpoint.isLoopback, world.credential == .creoID {
            return try await UnisonClient.connect(to: .host(endpoint.host, port: endpoint.port), trust: .skipVerify)
        }
        #endif
        let der = try await CertificateProbe.leafDER(of: endpoint)
        let presented = CertFingerprint(der: der)
        switch TrustDecision.decide(presented: presented, advertised: world.certSHA256, saved: savedPin) {
        case .trusted: break
        case .askUser: throw Halt.askTrust(presented, endpoint)
        case .mismatch:
            throw Halt.stop("証明書が登録済みのものと違います。別の機械につながっている可能性があるため、接続を止めました。Mac 側で指紋を確認してください。")
        }
        let secret: String
        do { secret = try await credential() } catch CreoAuth.Failure.signInRequired {
            throw Halt.stop("Creo ID のサインインが必要です。")
        }
        do {
            return try await UnisonClient.connect(to: .host(endpoint.host, port: endpoint.port), trust: .pinned(der), credential: Array(secret.utf8))
        } catch UnisonError.authenticationDenied {
            throw Halt.stop(world.credential == .pairing
                ? "ペアリングが無効です。Mac で新しいペアリング URL を作ってください。"
                : "この Mac の持ち主と、サインイン中の Creo ID が一致しません。")
        } catch UnisonError.channelRejected {
            throw Halt.stop("この Mac の Vantage Point は、まだ外からの接続に対応していません。Mac 側を更新してください。")
        }
    }

    /// 接続が使える間だけ戻らない。
    private func serve(_ conn: Connection) async {
        await withTaskGroup(of: Void.self) { group in
            group.addTask {
                for await event in conn.connectionEvents { if case .disconnected = event { return } }
            }
            group.addTask {
                // 受信だけでは切断に気づけないので、こちらから確かめる。
                while (try? await Task.sleep(for: .seconds(15))) != nil {
                    guard (try? await self.rpc(conn, channel: "daemon-control", "ping", [:], timeout: .seconds(5))) != nil else { return }
                }
            }
            group.addTask { await self.followRepos(conn) }
            await group.next()
            group.cancelAll()
        }
    }

    // MARK: - 要求

    private func authorized<T: Sendable>(_ conn: Connection, _ request: @Sendable () async throws -> T) async throws -> T {
        try await retryingAfterAuthentication(request) { try await self.reauthenticate(conn) }
    }

    /// 同じ接続のまま、新しい credential で認証し直す。同時に断られた要求は 1 回の認証を待つ。
    private func reauthenticate(_ conn: Connection) async throws {
        if let reauthentication { return try await reauthentication.value }
        let task = Task {
            do {
                try await conn.authenticate(Array(credential().utf8))
            } catch {
                // 繋ぎ直しの経路に任せる。続けられない理由なら、そこで止まって知らせる。
                await conn.disconnect()
                throw SessionError.notConnected
            }
        }
        reauthentication = task
        defer { reauthentication = nil }
        try await task.value
    }

    private func rpc(_ conn: Connection, channel: String, _ method: String, _ payload: JSONValue, timeout: Duration = .seconds(10)) async throws -> JSONValue {
        try await authorized(conn) { try await conn.call(channel: channel, method, payload, timeout: timeout) }
    }

    private func repoRPC(_ conn: Connection, _ repoPath: String, _ method: String, _ payload: JSONValue, timeout: Duration = .seconds(30)) async throws -> JSONValue {
        try await authorized(conn) { try await conn.repoCall(repoPath, method, payload, timeout: timeout) }
    }

    /// 購読まで済ませた channel を返す。
    private func subscribe<M: StreamChannelMeta>(_ conn: Connection, _ meta: M, _ payload: JSONValue) async throws -> StreamChannel<M> {
        try await authorized(conn) {
            let ch = try await conn.openChannel(meta)
            do {
                _ = try await ch.call("subscribe", payload)
                return ch
            } catch {
                await ch.close()
                throw error
            }
        }
    }

    // MARK: - repo と lane

    /// 稼働中の repo ごとに lane を購読し続ける。repo の増減は一定間隔で見直す。
    private func followRepos(_ conn: Connection) async {
        if let settings = try? await rpc(conn, channel: "daemon-control", "settings/get", [:]) {
            sink.yield(.chatAgents(ChatAgents.list(settings: settings)))
        }
        knownPins = nil
        await withTaskGroup(of: String?.self) { group in
            var following: Set<String> = [], known: [RepoInfo]?
            // nil は見直しの合図、文字列は購読が終わった repo。
            group.addTask { nil }
            for await ended in group {
                if let ended {
                    following.remove(ended)
                    continue
                }
                if Task.isCancelled { break }
                // 最初に開く lane を `#1–#8` から選べるよう、lane より先に読む。
                await pollPins(conn)
                if let reply = try? await rpc(conn, channel: "daemon-control", "repos/list", [:]) {
                    let repos = RepoInfo.list(reply)
                    if repos != known { sink.yield(.repos(repos)) }
                    known = repos
                    for repo in repos where repo.isRunning && following.insert(repo.path).inserted {
                        group.addTask {
                            await self.followLanes(conn, repoPath: repo.path)
                            return repo.path
                        }
                    }
                }
                group.addTask {
                    _ = try? await Task.sleep(for: .seconds(10))
                    return nil
                }
            }
            group.cancelAll()
        }
    }

    /// `pins/get` を知らない古い daemon は断ってくる。`#1–#8` が空のまま、ほかは普通に使える。
    private func pollPins(_ conn: Connection) async {
        let serial = pinSerial
        guard let reply = try? await rpc(conn, channel: "daemon-control", "pins/get", [:], timeout: .seconds(5)),
              reply["slots"]?.array != nil, serial == pinSerial else { return }
        let pins = FocusSlots(daemonJSON: reply)
        guard pins != knownPins else { return }
        knownPins = pins
        sink.yield(.pins(pins))
    }

    func setPins(_ slots: FocusSlots) async throws -> FocusSlots {
        pinSerial += 1
        // 失敗した時は、次に読んだ並びを必ず知らせて、画面を Mac に合わせる。
        knownPins = nil
        defer { pinSerial += 1 }
        let reply = try await rpc(online(), channel: "daemon-control", "pins/set", slots.daemonJSON)
        guard reply["slots"]?.array != nil else { throw SessionError.unconfirmed("保存した並びが返りません") }
        let saved = FocusSlots(daemonJSON: reply)
        knownPins = saved
        return saved
    }

    private func followLanes(_ conn: Connection, repoPath: String) async {
        guard let ch = try? await subscribe(conn, LanesChannel(), ["repo_path": .string(repoPath)]) else { return }
        for await event in ch.events where event["type"]?.string == "lanes_snapshot" {
            sink.yield(.lanes(repoPath: repoPath, LaneInfo.list(event["lanes"] ?? .null, repoPath: repoPath)))
        }
        await ch.close()
    }

    // MARK: - 会話

    func open(_ target: ConversationTarget?) async {
        guard target != self.target else { return }
        self.target = target
        await closeConversation()
        startConversation()
    }

    private func startConversation() {
        guard conversation == nil, let connection, let target else { return }
        conversation = Task {
            while !Task.isCancelled {
                await converse(connection, target)
                // 接続ごと切れた時は supervisor が畳む。channel だけの失敗なら、少し置いて張り直す。
                _ = try? await Task.sleep(for: .milliseconds(500))
            }
        }
    }

    private func closeConversation() async {
        conversation?.cancel()
        conversation = nil
        guard let open = gui else { return }
        gui = nil
        // 明示的に降りないと、daemon は見られていると思い続けて engine を休ませない。
        // 要求は channel ごとに順に処理されるので、送信中の submit が終わるまで待ってから閉じることにもなる。
        Task {
            _ = try? await open.channel.call("unsubscribe", [:], timeout: .seconds(35))
            await open.channel.close()
        }
    }

    private func converse(_ conn: Connection, _ target: ConversationTarget) async {
        guard let ch = try? await subscribe(conn, GuiChannel(), ConversationWire.subscribe(target)) else { return }
        guard !Task.isCancelled else { return await ch.close() }
        gui = (target, ch)
        heard = false
        // SDK の受信箱は 256 件で溢れるので、履歴を頼む前に読み始める。
        let demand = Task {
            do {
                let reply = try await ch.call("conversation_demand_start", ConversationWire.demandStart(target))
                if reply["status"]?.string == "not_chat" { sink.yield(.notChat(target)) }
            } catch where !heard {
                // repo の起動中などで断られた。何も届いていないので、channel ごと張り直して頼み直す。
                _ = try? await Task.sleep(for: .seconds(2))
                await ch.close()
            } catch {}
        }
        for await event in ch.events {
            guard let inner = event["event"] else { continue }
            heard = true
            var from = target
            from.session = event["session"]?.int ?? 1
            sink.yield(.conversation(from, inner))
        }
        demand.cancel()
        // cancel された時は closeConversation が channel を片付ける。
        if !Task.isCancelled {
            gui = nil
            await ch.close()
        }
    }

    private func openChannel(for target: ConversationTarget) throws -> StreamChannel<GuiChannel> {
        guard let gui, gui.target == target else { throw SessionError.notConnected }
        return gui.channel
    }

    private func online() throws -> Connection {
        guard let connection else { throw SessionError.notConnected }
        return connection
    }

    func submit(_ target: ConversationTarget, prompt: String, clientID: String) async throws {
        _ = try await openChannel(for: target).call("conversation_submit", ConversationWire.submit(target, prompt: prompt, clientID: clientID))
    }

    func respond(_ target: ConversationTarget, _ reply: PromptReply, thenMode: String?) async throws -> String? {
        let call = ConversationWire.respond(target, reply)
        switch call.channel {
        case .gui:
            // 途中で lane を離れても続きを送れるよう、同じ channel を持ったまま 2 つを送る。
            let channel = try openChannel(for: target)
            _ = try await channel.call(call.method, call.payload)
            guard let thenMode else { return nil }
            do {
                _ = try await channel.call("conversation_set_permission_mode", ConversationWire.setPermissionMode(target, mode: thenMode))
            } catch { return error.localizedDescription }
        case .repoProxy: _ = try await repoRPC(online(), target.repoPath, call.method, call.payload, timeout: .seconds(15))
        }
        return nil
    }

    func interrupt(_ target: ConversationTarget) async throws {
        _ = try await openChannel(for: target).call("conversation_interrupt", ConversationWire.interrupt(target))
    }

    func createChat(repoPath: String, laneKey: String, agent: String?) async throws -> Int {
        let reply = try await repoRPC(online(), repoPath, "conversation_session_create", ConversationWire.createSession(laneKey: laneKey, agent: agent))
        guard let session = reply["session"]?.int else { throw SessionError.unconfirmed("session 番号がありません") }
        return session
    }

    func startRepo(name: String) async throws {
        _ = try await rpc(online(), channel: "daemon-control", "repos/start", ["name": .string(name)], timeout: .seconds(30))
    }

    func board(repoPath: String, laneName: String) async throws -> [BoardItem] {
        BoardItem.list(try await repoRPC(online(), repoPath, "read_board", ConversationWire.readBoard(laneName: laneName)))
    }
}
