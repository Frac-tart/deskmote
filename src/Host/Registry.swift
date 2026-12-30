import Foundation
import Security

// データ保護キーチェーンはプロビジョニングが要るので、直接配布するこのアプリではログインキーチェーンを使う。
struct Registry {
    private(set) var names: [String: String] = [:]
    private var memory: [String: Data]?
    private let base: [String: Any] = [
        kSecClass as String: kSecClassGenericPassword,
        kSecAttrService as String: "lab.gin.MacRemoteHost.phones"
    ]

    init(ephemeral: Bool) throws {
        #if DEBUG
        if ephemeral { memory = [:]; return }
        #endif
        var query = base
        query[kSecMatchLimit as String] = kSecMatchLimitAll
        query[kSecReturnAttributes as String] = true
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecItemNotFound { return }
        guard status == errSecSuccess, let rows = result as? [[String: Any]] else {
            throw CocoaError(.fileReadNoPermission)
        }
        for row in rows {
            if let id = row[kSecAttrAccount as String] as? String {
                names[id] = row[kSecAttrLabel as String] as? String ?? id
            }
        }
    }

    private func item(_ id: String) -> [String: Any] {
        var query = base
        query[kSecAttrAccount as String] = id
        return query
    }

    func key(_ id: String) throws -> Data? {
        if let memory { return memory[id] }
        guard names[id] != nil else { return nil }
        var query = item(id)
        query[kSecReturnData as String] = true
        var value: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &value)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess, let data = value as? Data, data.count == 32 else {
            throw CocoaError(.fileReadNoPermission)
        }
        return data
    }

    mutating func add(_ id: String, name: String, key: Data) -> Bool {
        if memory != nil { memory?[id] = key }
        else {
            var query = item(id)
            query[kSecAttrLabel as String] = name
            query[kSecValueData as String] = key
            query[kSecAttrSynchronizable as String] = false
            let changes = [kSecAttrLabel as String: name, kSecValueData as String: key] as [String: Any]
            let status = SecItemUpdate(item(id) as CFDictionary, changes as CFDictionary)
            if status == errSecItemNotFound {
                guard SecItemAdd(query as CFDictionary, nil) == errSecSuccess else { return false }
            } else if status != errSecSuccess { return false }
        }
        names[id] = name
        return true
    }

    mutating func remove(_ id: String) -> Bool {
        if memory != nil { memory?[id] = nil }
        else {
            let status = SecItemDelete(item(id) as CFDictionary)
            guard status == errSecSuccess || status == errSecItemNotFound else { return false }
        }
        names[id] = nil
        return true
    }
}
