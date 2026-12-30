import SwiftUI

@main
struct HostApp: App {
    @NSApplicationDelegateAdaptor(Host.self) var host

    var body: some Scene {
        MenuBarExtra(Host.displayName, systemImage: host.connected == nil ? "desktopcomputer" : "iphone.and.arrow.forward") {
            Text(host.status)
            if let progress = host.fileProgress { Text(progress).lineLimit(1).truncationMode(.middle) }
            Button("iPhone を追加…") {
                host.addPhone()
                host.showSettings()
            }
            Button("設定…") { host.showSettings() }.keyboardShortcut(",")
            Button("接続を切る") { host.disconnect() }.disabled(host.connected == nil)
            Divider()
            Button("アップデートを確認…", action: host.checkUpdates)
                .disabled(!host.canCheckUpdates)
            Link("サポート", destination: Host.support)
            Divider()
            Button("終了") { NSApp.terminate(nil) }.keyboardShortcut("q")
        }
    }
}

struct SettingsView: View {
    @ObservedObject var host: Host

    var body: some View {
        Form {
            Section {
                HStack {
                    Label(host.status, systemImage: "desktopcomputer").lineLimit(1)
                    Spacer()
                    if host.connected != nil { Button("接続を切る") { host.disconnect() } }
                }
                if !host.failedPorts.isEmpty { Text("ポート 47600 を使えません").foregroundStyle(.red) }
                else if host.listening.isEmpty && host.connected == nil {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Mac で Tailscale に接続してください")
                        Link("Tailscale を入手", destination: URL(string: "https://tailscale.com/download/mac")!)
                    }
                }
                Toggle("ログイン時に起動", isOn: Binding(get: { host.login }, set: host.setLogin))
                if let issue = host.issue { Text(issue).foregroundStyle(.red) }
            }
            Section("共有") {
                Toggle("クリップボード", isOn: $host.clipboard)
                Toggle("ファイルの受け取り", isOn: $host.files)
            }
            .toggleStyle(.switch)
            Section("登録済みの iPhone") {
                if let notice = host.notice { Label(notice, systemImage: "checkmark.circle") }
                if host.pairing != nil {
                    if let request = host.request {
                        PairEntry(host: host, request: request).id(request.peer.handshake.id)
                    } else {
                        Text("3分以内に iPhone でこの Mac を選んでください。")
                    }
                    Button("キャンセル", action: host.cancelPair)
                } else {
                    Button("iPhone を追加", systemImage: "plus", action: host.addPhone)
                        .buttonStyle(.borderedProminent)
                }
                ForEach(host.devices.keys.sorted(), id: \.self) { id in
                    HStack {
                        Label(host.devices[id] ?? id, systemImage: "iphone").lineLimit(1)
                        Spacer()
                        Button("登録を解除") { host.revoking = id }
                    }
                }
            }
            Section("権限") {
                permission("画面収録", host.screen, "ScreenCapture")
                permission("アクセシビリティ", host.accessibility, "Accessibility")
            }
            Section(Host.displayName) {
                LabeledContent("バージョン", value: Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "—")
                HStack(spacing: 16) {
                    Link("サポート", destination: Host.support)
                    if let file = Bundle.main.url(forResource: "Licenses", withExtension: "txt") {
                        Button("ライセンス") { NSWorkspace.shared.open(file) }.buttonStyle(.link)
                    }
                }
                Text("Tailscale は Tailscale Inc. の商標です。Mac と iPhone は Apple Inc. の商標です。開発者は両社と提携していません。")
                    .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
        }
        .formStyle(.grouped)
        .frame(width: 470, height: 610)
        .onDisappear { host.cancelPair() }
        .alert("登録を解除しますか？", isPresented: Binding(
            get: { host.revoking != nil }, set: { if !$0 { host.revoking = nil } }), presenting: host.revoking) { id in
                Button("解除", role: .destructive) { host.revoke(id) }
                Button("キャンセル", role: .cancel) {}
            } message: { id in
                Text("「\(host.devices[id] ?? id)」から再び接続するには登録が必要です。")
            }
    }

    private func permission(_ title: String, _ allowed: Bool, _ pane: String) -> some View {
        HStack {
            Text(title)
            Spacer()
            if allowed {
                Label("許可済み", systemImage: "checkmark.circle").foregroundStyle(.secondary)
            } else {
                Text("未許可").foregroundStyle(.secondary)
                Button("システム設定を開く") {
                    // 許可を求めておかないと、システム設定の一覧にこのアプリが出ない
                    if pane == "ScreenCapture" {
                        CGRequestScreenCaptureAccess()
                    } else {
                        _ = AXIsProcessTrustedWithOptions(["AXTrustedCheckOptionPrompt": true] as CFDictionary)
                    }
                    if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_\(pane)") {
                        NSWorkspace.shared.open(url)
                    }
                }
                .accessibilityLabel("\(title)のシステム設定を開く")
            }
        }
    }
}

private struct PairEntry: View {
    @ObservedObject var host: Host
    let request: Host.Request
    private typealias CodeState = SwiftUI.State<String>
    @CodeState private var code = ""
    @SwiftUI.FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(request.name).font(.headline)
            if let previous = host.devices[request.device] {
                Text("登録済みの \(previous) を置き換えます")
            }
            HStack {
                TextField("iPhone に表示された6桁の番号", text: $code)
                    .focused($focused)
                    .textFieldStyle(.roundedBorder)
                    .monospacedDigit()
                    .onChange(of: code) { _, value in
                        code = String(value.filter { $0.isASCII && $0.isNumber }.prefix(6))
                    }
                Button("登録") { host.submit(code, for: request.peer.handshake.id) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(code.count != 6)
            }
        }
        .onAppear { focused = true }
    }
}
