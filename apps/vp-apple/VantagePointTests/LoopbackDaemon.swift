import Foundation
@testable import UnisonClient
@testable import VantagePoint

/// 通信路を持たない daemon。SDK の channel はそのまま使い、`gui` channel に届いた要求を順に控える。
actor LoopbackDaemon {
    struct Request: Equatable {
        /// `data` か `view`。
        var kind: String
        var lane: String
        var method: String
        var session: Int?
    }

    private struct Subscription {
        var kind: String, lane: String, stream: PipeStream
    }

    private(set) var requests: [Request] = []
    /// 開いている `gui` の購読。降りるか、stream が閉じると消える。
    private var open: [Int: Subscription] = [:]
    private var nextStream = 0
    private var refusals = 0
    private var chatterSession: Int?
    private var holdsViewReply = false
    private var heldReplies: [CheckedContinuation<Void, Never>] = []

    nonisolated func connection() -> Connection { Connection(transport: LoopbackTransport(daemon: self)) }

    // MARK: - 仕込みと観測

    /// 次の `conversation_demand_start` を 1 回断る。断る前に `chatter` の session の event を流す。
    func refuseNextDemand(chatter: Int) { (refusals, chatterSession) = (1, chatter) }
    func holdViewReply() { holdsViewReply = true }
    func releaseViewReply() {
        holdsViewReply = false
        for reply in heldReplies { reply.resume() }
        heldReplies = []
    }

    /// daemon の側から、その購読の channel だけを閉じる。
    func drop(_ kind: String) async {
        for (id, subscription) in open where subscription.kind == kind {
            open[id] = nil
            await subscription.stream.close()
        }
    }

    var openTopics: [String] { open.values.map { "\($0.kind) \($0.lane)" }.sorted() }
    func count(_ method: String, _ kind: String, _ lane: String) -> Int {
        requests.filter { $0.method == method && $0.kind == kind && $0.lane == lane }.count
    }

    // MARK: - 配線

    fileprivate func accept() -> PipeStream {
        let up = Pipe(), down = Pipe()
        let server = PipeStream(reading: up, writing: down)
        nextStream += 1
        let id = nextStream
        Task { await serve(server, id) }
        return PipeStream(reading: down, writing: up)
    }

    private func serve(_ stream: PipeStream, _ id: Int) async {
        var reader = FrameReader()
        while let chunk = await stream.receive() {
            reader.append(chunk)
            while let body = (try? reader.nextFrame()) ?? nil {
                guard case .protocolMessage(let message)? = try? Framing.decodeFrameBody(body) else { continue }
                await answer(message, stream, id)
            }
        }
        open[id] = nil
    }

    private func answer(_ message: Protocol_ProtocolMessage, _ stream: PipeStream, _ id: Int) async {
        var reply = Protocol_ProtocolMessage()
        reply.id = message.id
        reply.method = message.method
        reply.msgType = .response
        reply.payload = Data(#"{"status":"ok"}"#.utf8)
        let payload = JSONValue(data: message.payload) ?? .null
        let topic = (payload["pattern"]?.string ?? "").split(separator: "/").map(String.init)
        if message.method == "subscribe", topic.count == 5 {
            open[id] = Subscription(kind: topic[2], lane: topic[3], stream: stream)
        }
        if let subscription = open[id] {
            requests.append(Request(kind: subscription.kind, lane: subscription.lane, method: message.method, session: payload["session"]?.int))
            switch message.method {
            case "subscribe" where subscription.kind == "view" && holdsViewReply:
                await withCheckedContinuation { heldReplies.append($0) }
            case "unsubscribe":
                open[id] = nil
            case "conversation_demand_start" where refusals > 0:
                refusals -= 1
                if let chatterSession { await push(stream, session: chatterSession) }
                // 先に流した event が読まれてから断る。
                _ = try? await Task.sleep(for: .milliseconds(200))
                reply.msgType = .error
                reply.payload = Data(#"{"error":"repo is starting"}"#.utf8)
            default: break
            }
        }
        await send(reply, on: stream)
    }

    private func push(_ stream: PipeStream, session: Int) async {
        var event = Protocol_ProtocolMessage()
        event.method = "pane"
        event.msgType = .event
        event.payload = Data(#"{"session":\#(session),"event":{"kind":"replay_start"}}"#.utf8)
        await send(event, on: stream)
    }

    private func send(_ message: Protocol_ProtocolMessage, on stream: PipeStream) async {
        if let frame = try? Framing.encodeProtocolFrame(message) { await stream.send(frame) }
    }
}

/// 片方向の byte 列。
private actor Pipe {
    private var buffer: [Data] = []
    private var finished = false
    private var waiter: CheckedContinuation<Data?, Never>?

    func push(_ data: Data) {
        guard !finished else { return }
        if let waiter {
            self.waiter = nil
            waiter.resume(returning: data)
        } else {
            buffer.append(data)
        }
    }

    func finish() {
        finished = true
        waiter?.resume(returning: nil)
        waiter = nil
    }

    func pop() async -> Data? {
        if !buffer.isEmpty { return buffer.removeFirst() }
        if finished { return nil }
        return await withCheckedContinuation { waiter = $0 }
    }
}

private struct PipeStream: ChannelStream {
    let reading: Pipe, writing: Pipe
    func send(_ bytes: Data) async { await writing.push(bytes) }
    func receive() async -> Data? { await reading.pop() }
    func close() async {
        await writing.finish()
        await reading.finish()
    }
}

/// 閉じると、開いた stream も全部閉じる（実物の QUIC と同じ）。
private actor LoopbackTransport: ChannelTransport {
    private let daemon: LoopbackDaemon
    private let incoming = Pipe()
    private var streams: [PipeStream] = []
    private var closed = false

    init(daemon: LoopbackDaemon) { self.daemon = daemon }

    func openStream() async throws -> any ChannelStream {
        let stream = await daemon.accept()
        guard !closed else {
            await stream.close()
            throw UnisonError.notConnected
        }
        streams.append(stream)
        return stream
    }

    func acceptStream() async throws -> (any ChannelStream)? {
        _ = await incoming.pop()
        return nil
    }

    func close() async {
        closed = true
        for stream in streams { await stream.close() }
        await incoming.finish()
    }
}
