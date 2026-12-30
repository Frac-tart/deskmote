import AppKit
import Sparkle
import ServiceManagement
import SwiftUI
import SystemConfiguration

@MainActor
final class Host: NSObject, ObservableObject, NSApplicationDelegate {
    static let displayName = Bundle.main.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String
        ?? ProcessInfo.processInfo.processName
    static let support = URL(string: "https://frac-tart.github.io/deskmote/support.html")!
    private var updates: SPUStandardUpdaterController?
    @Published private(set) var canCheckUpdates = false
    private var updateObservation: NSKeyValueObservation?

    func checkUpdates() { updates?.updater.checkForUpdates() }

    let launch = Launch()
    private let transport = Transport()
    private var registry: Registry?
    let virtual = VirtualScreen()
    @Published var fileProgress: String?
    @Published var clipboard = true {
        didSet {
            if !launch.test { UserDefaults.standard.set(!clipboard, forKey: "disableClipboard") }
            session?.transfers.settingsChanged()
        }
    }
    @Published var files = true {
        didSet {
            if !launch.test { UserDefaults.standard.set(!files, forKey: "disableFiles") }
            session?.transfers.settingsChanged()
        }
    }
    private var session: Session?
    private var clock: Task<Void, Never>?
    private var window: NSWindow?
    private var hostID = UUID().uuidString
    /// ProcessInfo.hostName は DNS を引いて数秒から1分ほど止まることがあるので使わない
    private var computerName: String { SCDynamicStoreCopyComputerName(nil, nil) as String? ?? "Mac" }
    private var now: Double { HostClock.now }
    @Published var listening = Set<String>()
    @Published private(set) var pairing: PairWindow?
    @Published var failedPorts = Set<String>()
    @Published var notice: String?
    struct Request {
        let peer: Peer
        let device, name, hostName: String
        let secrets: SessionSecrets
    }
    @Published private(set) var request: Request?
    @Published var devices: [String: String] = [:]
    @Published var connected: String?
    @Published var screen = false
    @Published var accessibility = false
    @Published var login = SMAppService.mainApp.status == .enabled
    @Published var issue: String?
    @Published var revoking: String?

    var status: String {
        if let connected { return "接続中　" + connected }
        if registry == nil { return "キーチェーンを開けません" }
        return listening.isEmpty ? "Tailscale の接続待ち" : "接続待ち"
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        guard !CommandLine.arguments.contains("-XCTest"), ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] == nil else { return }
        if let key = Bundle.main.object(forInfoDictionaryKey: "SUPublicEDKey") as? String,
           Data(base64Encoded: key)?.count == 32 {
            let controller = SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: nil, userDriverDelegate: nil)
            updates = controller
            updateObservation = controller.updater.observe(\.canCheckForUpdates, options: [.initial, .new]) { [weak self] _, change in
                let enabled = change.newValue ?? false
                Task { @MainActor in self?.canCheckUpdates = enabled }
            }
        }
        if !launch.ephemeral {
            let defaults = UserDefaults.standard
            hostID = defaults.string(forKey: "hostID") ?? hostID
            defaults.set(hostID, forKey: "hostID")
        }
        if !launch.test {
            clipboard = !UserDefaults.standard.bool(forKey: "disableClipboard")
            files = !UserDefaults.standard.bool(forKey: "disableFiles")
        }
        transport.owner = self
        if launch.autoPair { addPhone() }
        registry = try? Registry(ephemeral: launch.ephemeral)
        devices = registry?.names ?? [:]
        let ready = launch.test || (CGPreflightScreenCaptureAccess() && AXIsProcessTrusted())
        // 利用者が開いたときは必ず画面を出す。ログイン時の自動起動では、準備が済んでいれば出さない
        let event = NSAppleEventManager.shared().currentAppleEvent
        let atLogin = event?.eventID == AEEventID(kAEOpenApplication)
            && event?.paramDescriptor(forKeyword: AEKeyword(keyAEPropData))?.enumCodeValue == OSType(keyAELaunchedAsLogInItem)
        if !atLogin || launch.autoPair || !ready || devices.isEmpty { showSettings() }
        clock = Task {
            var next = 0.0, check = 0.0
            while !Task.isCancelled {
                if now >= next {
                    next = now + 10
                    if registry == nil {
                        registry = try? Registry(ephemeral: launch.ephemeral)
                        devices = registry?.names ?? [:]
                    }
                    transport.refresh(loopback: launch.loopback, port: launch.port)
                }
                if now >= check {
                    check = now + 1
                    let capture = launch.test || CGPreflightScreenCaptureAccess()
                    let control = launch.test || AXIsProcessTrusted()
                    if screen != capture { screen = capture }
                    if accessibility != control { accessibility = control }
                    session?.refresh(capture: capture, control: control)
                }
                transport.expire(now)
                if let pairing, now >= pairing.deadline { cancelPair() }
                try? await Task.sleep(for: .milliseconds(100))
            }
        }
    }

    /// 起動中にもう一度開かれたとき
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        showSettings()
        return false
    }

    func showSettings() {
        login = SMAppService.mainApp.status == .enabled
        if window == nil {
            let made = NSWindow(contentViewController: NSHostingController(rootView: SettingsView(host: self)))
            made.title = Self.displayName
            made.styleMask = [.titled, .closable, .miniaturizable]
            made.isReleasedWhenClosed = false
            made.center()
            window = made
        }
        NSApp.activate(ignoringOtherApps: true)
        window?.deminiaturize(nil)
        window?.makeKeyAndOrderFront(nil)
    }

    func applicationWillTerminate(_ notification: Notification) {
        clock?.cancel()
        disconnect()
        virtual.remove()
        transport.shutdown()
    }

    func addPhone() {
        guard pairing == nil else { return }
        issue = nil
        notice = nil
        pairing = PairWindow(now: now)
    }

    func cancelPair() {
        let id = pairing?.owner
        pairing = nil
        if let id { transport.cancelPair(id) }
        request = nil
    }

    func revoke(_ id: String) {
        guard registry?.remove(id) == true else { issue = "登録を解除できませんでした"; return }
        devices[id] = nil
        if session?.peer.device == id { drop(session?.peer, .revoked) }
    }

    func disconnect() { drop(session?.peer) }

    func drop(_ peer: Peer?, _ reason: DenyReason? = nil) {
        guard let peer else { return }
        if session?.peer === peer {
            session?.stop()
            session = nil
            connected = nil
        }
        if pairing?.owner == peer.handshake.id {
            if pairing?.revealed == true { pairing = nil; request = nil }
            else { pairing?.release(peer.handshake.id) }
        }
        transport.forget(peer)
        peer.close(reason)
    }

    func receive(_ blob: BlobPacket, from peer: Peer) {
        guard session?.peer === peer else { drop(peer); return }
        session?.transfers.receive(blob)
    }

    func handle(_ message: ClientMessage, from peer: Peer) {
        if session?.peer === peer { session?.handle(message); return }
        guard now < peer.deadline else { drop(peer); return }
        #if DEBUG
        if launch.autoPair && launch.loopback && peer.address != "127.0.0.1" { drop(peer); return }
        #endif
        guard let registry else { drop(peer, .unavailable); return }
        let result = peer.handshake.step(message, pairing: &pairing, now: now, lookup: registry.key)
        switch result {
        case .close: drop(peer)
        case .deny(let reason): drop(peer, reason)
        case .reply(let reply): peer.send(reply)
        case let .opened(reply, secrets):
            peer.send(reply)
            peer.keys = secrets
            peer.channel.secure(secrets, client: false)
        case let .accept(id, proof):
            accept(peer, id, computerName, proof)
        case let .prompt(id, name, secrets):
            guard let pairing, now < pairing.deadline else { drop(peer); return }
            if let active = session?.peer.device, active != id { drop(peer, .busy); return }
            let host = computerName
            guard Wire.validName(host) else { drop(peer); return }
            peer.deadline = pairing.deadline
            request = Request(peer: peer, device: id, name: name, hostName: host, secrets: secrets)
            showSettings()
            peer.send(.confirm(hostName: host, platform: .mac))
            #if DEBUG
            if let path = launch.pairLog {
                try? Data((secrets.code + "\n").utf8).write(to: URL(fileURLWithPath: path), options: .atomic)
            }
            if launch.accept { submit(secrets.code, for: peer.handshake.id) }
            #endif
        }
    }

    func submit(_ code: String, for token: UUID) {
        guard let request, pairing?.owner == token, token == request.peer.handshake.id else { return }
        let peer = request.peer
        guard now < peer.deadline else { drop(peer); return }
        guard code == request.secrets.code else {
            issue = "番号が違います。もう一度「iPhone を追加」を押してください。"
            drop(peer, .wrongCode)
            return
        }
        let id = request.device
        if let active = session?.peer.device, active != id { drop(peer, .busy); return }
        let key = request.secrets.registration
        guard registry?.add(id, name: request.name, key: key.withUnsafeBytes({ Data($0) })) == true else {
            issue = "鍵を保存できませんでした"
            drop(peer, .unavailable)
            return
        }
        devices[id] = request.name
        self.request = nil
        pairing = nil
        notice = request.name + " を登録しました"
        accept(peer, id, request.hostName, request.secrets.proof(key: key, side: .host))
    }

    private func accept(_ peer: Peer, _ id: String, _ name: String, _ proof: Data) {
        guard Wire.validName(name) else { drop(peer); return }
        if let active = session?.peer.device, active != id { drop(peer, .busy); return }
        disconnect()
        peer.device = id
        peer.channel.authenticatedLimit = Wire.maxControlFrame
        connected = devices[id] ?? id
        peer.send(.welcome(hostID: hostID, hostName: name, platform: .mac, mac: proof))
        session = Session(peer: peer, launch: launch)
        session?.refresh(capture: screen, control: accessibility)
    }

    func setLogin(_ enabled: Bool) {
        do {
            if enabled { try SMAppService.mainApp.register() }
            else { try SMAppService.mainApp.unregister() }
            login = SMAppService.mainApp.status == .enabled
            if enabled && !login { issue = "システム設定の「ログイン項目」で許可してください" }
        } catch { issue = "ログイン時の設定を変更できませんでした" }
    }
}
