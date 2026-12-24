import SwiftUI

/// Creo ID の削除を申請する画面（App Review Guideline 5.1.1(v)）。
struct DeleteAccountView: View {
    let account: CreoAccount
    @Environment(CockpitStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @State private var confirming = false
    @State private var isSending = false
    @State private var errorMessage: String?
    @State private var accepted: AccountDeletionResult?

    var body: some View {
        NavigationStack {
            Form {
                Section("削除するアカウント") {
                    Text(account.sub == nil ? "次の画面でサインインする Creo ID" : account.label)
                }
                Section("削除されるもの") {
                    Text("Creo ID は、Vantage Point と Creo Memories で共通のアカウントです。申請すると Creo Memories は使えなくなり、この端末の Vantage Point からはサインアウトします。")
                    Text("Creo Memories で所有している Atlas と、その中のあなたの記憶・添付ファイルも削除の対象です。申請するとすぐ、ほかの人はあなたの記憶を見られなくなります。")
                    Text("ほかの人の Atlas にあるあなたの記憶と添付ファイルは、削除の後も Atlas の所有者のもとに残ります。")
                    Text("Mac の Vantage Point にある repo や会話は削除されません。")
                }
                Section("削除の時期と取り消し") {
                    Text("申請から 30 日後に削除が始まります。30 日以内なら、Creo Memories アプリに同じ Creo ID でサインインして取り消せます。アプリを使えない時は、お問い合わせ先へお知らせください。")
                    Text("App Store で購入した定期購入は自動では止まりません。Apple Account のサブスクリプション設定で解約してください。Web で契約した定期購入は、申請すると自動更新が止まり、削除を取り消しても再開しません。")
                }
                Section("Apple でサインインした場合") {
                    Text("連携は、iOS の「設定」→ ユーザー名 →「サインインとセキュリティ」→「Apple でサインイン」から解除できます。")
                }
                Section("お問い合わせ") {
                    Link("contact@anycreative.tech", destination: URL(string: "mailto:contact@anycreative.tech")!)
                }
                Section {
                    Button(isSending ? "申請しています…" : "アカウントを削除", role: .destructive) { confirming = true }
                        .disabled(isSending)
                        .confirmationDialog("アカウントを削除しますか？", isPresented: $confirming, titleVisibility: .visible) {
                            Button("削除を申請", role: .destructive) { Task { await delete() } }
                            Button("キャンセル", role: .cancel) {}
                        } message: {
                            Text("本人確認のため、サインインの画面が開きます。確認できると、削除を申請します。")
                        }
                } footer: {
                    if let errorMessage { Text(errorMessage).foregroundStyle(.red) }
                }
            }
            .navigationTitle("アカウントの削除")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("閉じる") { dismiss() }.disabled(isSending) }
            .alert("削除を受け付けました", isPresented: .constant(accepted != nil), presenting: accepted) { _ in
                Button("閉じる") { dismiss() }
            } message: { result in
                if let date = result.deleteAfterDate { Text("\(date.formatted(date: .long, time: .omitted))以降に削除されます。この端末からはサインアウトしました。") }
                else { Text("この端末からはサインアウトしました。") }
            }
        }
        .interactiveDismissDisabled(isSending)
        // RootView は http(s) 以外のリンクを開かせない。ここのリンクは自分で書いたものだけなので、mailto も開く。
        .environment(\.openURL, OpenURLAction { _ in .systemAction })
    }

    private func delete() async {
        isSending = true
        errorMessage = nil
        defer { isSending = false }
        do {
            accepted = try await store.deleteAccount(account)
        } catch is CancellationError {
            // 本人が認証画面を閉じただけなので、何も言わない。
        } catch {
            errorMessage = error.localizedDescription
        }
    }
}
