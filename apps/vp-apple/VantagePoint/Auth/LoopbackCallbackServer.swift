import Foundation
import Network

/// サインイン中だけ 127.0.0.1 で待つ、1 回きりの callback 受け口。外の network からは届かない。
actor LoopbackCallbackServer {
    struct Unavailable: Error, LocalizedError {
        var errorDescription: String? { "サインインの受け口（127.0.0.1:32800）を開けませんでした。もう一度お試しください。" }
    }

    private let listener: NWListener
    private let state: String
    private let queue = DispatchQueue(label: "tech.anycreative.vp.callback")
    private var result: Result<String, any Error>?
    private var waiter: CheckedContinuation<String, any Error>?

    private init(listener: NWListener, state: String) {
        self.listener = listener
        self.state = state
    }

    /// 直前のサインインを閉じた port は、OS が手放すまで少しかかる。
    static func start(port: UInt16, state: String) async throws -> LoopbackCallbackServer {
        for _ in 0..<20 {
            if let server = try? await startOnce(port: port, state: state) { return server }
            try await Task.sleep(for: .milliseconds(100))
        }
        throw Unavailable()
    }

    private static func startOnce(port: UInt16, state: String) async throws -> LoopbackCallbackServer {
        let params = NWParameters.tcp
        params.allowLocalEndpointReuse = true
        params.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: NWEndpoint.Port(rawValue: port)!)
        let server = LoopbackCallbackServer(listener: try NWListener(using: params), state: state)
        try await server.listen()
        return server
    }

    /// state の合う callback を待つ。Task の cancel と `stop()` でも戻る。
    func waitForCode() async throws -> String {
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { cont in
                if let result { cont.resume(with: result) }
                else if waiter != nil { cont.resume(throwing: Unavailable()) }
                else { waiter = cont }
            }
        } onCancel: {
            Task { await self.stop() }
        }
    }

    func stop() {
        listener.cancel()
        finish(.failure(CancellationError()))
    }

    private func listen() async throws {
        let (states, sink) = AsyncStream<NWListener.State>.makeStream()
        listener.stateUpdateHandler = { sink.yield($0) }
        listener.newConnectionHandler = { [weak self] conn in
            guard let self else { return conn.cancel() }
            Task { await self.serve(conn) }
        }
        listener.start(queue: queue)
        for await state in states {
            switch state {
            case .ready: return
            case .failed, .cancelled: throw Unavailable()
            default: continue
            }
        }
        listener.cancel()
        throw CancellationError()
    }

    private func serve(_ conn: NWConnection) async {
        conn.start(queue: queue)
        let timeout = Task {
            try await Task.sleep(for: .seconds(5))
            conn.cancel()
        }
        defer { timeout.cancel() }
        guard let line = await Self.readRequestLine(conn) else { return conn.cancel() }
        let request = CallbackRequest.parse(requestLine: line, state: state)
        await Self.reply(conn, found: request != .ignored)
        switch request {
        case .code(let code): finish(.success(code))
        case .denied(let why): finish(.failure(CreoAuth.Failure.rejected(why)))
        case .ignored: break
        }
    }

    private func finish(_ value: Result<String, any Error>) {
        guard result == nil else { return }
        result = value
        waiter?.resume(with: value)
        waiter = nil
    }

    private static func readRequestLine(_ conn: NWConnection) async -> String? {
        var head = Data()
        while head.range(of: Data("\r\n\r\n".utf8)) == nil {
            guard head.count < 16 * 1024 else { return nil }
            let chunk: Data? = await withCheckedContinuation { cont in
                conn.receive(minimumIncompleteLength: 1, maximumLength: 4096) { data, _, _, _ in cont.resume(returning: data) }
            }
            guard let chunk, !chunk.isEmpty else { return nil }
            head.append(chunk)
        }
        return String(decoding: head, as: UTF8.self).components(separatedBy: "\r\n").first
    }

    private static func reply(_ conn: NWConnection, found: Bool) async {
        let body = found ? "<!doctype html><meta charset=\"utf-8\"><title>Vantage Point</title><p>確認しました。アプリに戻ってください。</p>" : ""
        let head = "HTTP/1.1 \(found ? "200 OK" : "404 Not Found")\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: \(body.utf8.count)\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
        await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
            conn.send(content: Data((head + body).utf8), contentContext: .finalMessage, isComplete: true,
                      completion: .contentProcessed { _ in cont.resume() })
        }
    }
}
