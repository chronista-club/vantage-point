import Foundation
import UnisonClient

/// event の payload をそのまま受け取る channel。
struct GuiChannel: StreamChannelMeta {
    typealias Event = JSONValue
    static let name = "gui"
}

struct LanesChannel: StreamChannelMeta {
    typealias Event = JSONValue
    static let name = "lanes"
}

extension RawRequestChannel {
    /// JSON で 1 往復する。相手の拒否は `refused`、届いたか分からない失敗は `unconfirmed`。
    func call(_ method: String, _ payload: JSONValue, timeout: Duration = .seconds(30)) async throws -> JSONValue {
        let data: Data
        do {
            data = try await requestRaw(method: method, payload: payload.encoded(), timeout: timeout)
        } catch let error as UnisonError {
            // server の Error frame は payload（JSON）がそのまま入る。切断の理由は JSON にならない。
            if case .transport(let body) = error, let json = JSONValue(data: Data(body.utf8)), let why = DaemonReply.error(in: json) {
                throw SessionError.refused(why)
            }
            throw SessionError.unconfirmed(error.shortText)
        }
        guard let reply = JSONValue(data: data) else { throw SessionError.unconfirmed("応答を読めません") }
        if let why = DaemonReply.error(in: reply) { throw SessionError.refused(why) }
        return reply
    }
}

extension Connection {
    /// 1 往復ごとに channel を開閉する（daemon は channel ごとに逐次処理するので、長い処理に巻き込まれない）。
    func call(channel: String, _ method: String, _ payload: JSONValue, timeout: Duration = .seconds(10)) async throws -> JSONValue {
        let ch = try await open(channel)
        do {
            let reply = try await ch.call(method, payload, timeout: timeout)
            await ch.close()
            return reply
        } catch {
            await ch.close()
            throw error
        }
    }

    func repoCall(_ repoPath: String, _ method: String, _ payload: JSONValue, timeout: Duration = .seconds(30)) async throws -> JSONValue {
        let ch = try await open("repo-proxy")
        do {
            do {
                _ = try await ch.call("subscribe", ["repo_path": .string(repoPath)])
            } catch SessionError.unconfirmed(let why) {
                // 本題はまだ送っていないので、届いていないと言い切れる。
                throw SessionError.refused(why)
            }
            let reply = try await ch.call(method, payload, timeout: timeout)
            await ch.close()
            return reply
        } catch {
            await ch.close()
            throw error
        }
    }

    private func open(_ name: String) async throws -> RawStreamChannel {
        do { return try await openRawChannel(name) } catch let error as UnisonError { throw SessionError.refused(error.shortText) }
    }
}

extension UnisonError {
    var shortText: String {
        switch self {
        case .transport(let why): why
        case .notConnected: "切断されました"
        case .channelRejected(let channel, _): "\(channel) に対応していません"
        case .codec: "応答を読めません"
        case .timeout: "時間内に応答がありません"
        case .authenticationDenied: "認証が拒否されました"
        case .notImplemented: "未対応の操作です"
        }
    }
}
