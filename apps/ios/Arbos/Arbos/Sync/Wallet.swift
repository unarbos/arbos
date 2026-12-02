// The wallet every user has (crates/arbos-wallet): one 12-word phrase, kept in the iCloud
// Keychain, is their TAO account and the key to their encrypted chat history. It is made on
// the account's first encrypting device and shown once; every later device of theirs gets it
// from iCloud Keychain (or the person types it) and opens the history with it. The relay never
// sees it.

import Foundation
import Security
import ArbosFFI

/// The one wallet step that can be on screen.
enum WalletPrompt: Identifiable, Equatable {
    /// A phrase was just made: show it once.
    case backup(String)
    /// The account's history is locked on this device: ask for the phrase.
    case restore

    var id: String {
        switch self {
        case .backup: return "backup"
        case .restore: return "restore"
        }
    }
}

enum Wallet {
    /// TAO cheques are off: nothing in the app signs or cashes one. What kept them off is fixed
    /// in code — the payee address is shown, pinned per person and signed exactly as shown;
    /// cheques expire (`arbos_wallet::chain::CHEQUE_PERIOD`, ~7 h) and their signature is
    /// checked when read; numbers are kept per address and only used by a sent cheque — but
    /// none of it has run on a phone. Turn this on only after an end-to-end test on a device
    /// against a local subtensor: send, cash, cash twice, let one expire, change the payee's
    /// linked address, kill the app mid-cash and reopen it.
    static let chequesEnabled = false

    /// A cheque this device signed and sent: it holds its number until the chain has moved
    /// past it or it has expired.
    struct Issued: Codable, Equatable {
        let nonce: UInt64
        /// Unix seconds, estimated from block time.
        let expiresAt: UInt64
    }

    /// Expiry is an estimate (blocks can run late): a number is only reused this long after.
    static let expiryMargin: UInt64 = 3600

    /// The number for the next cheque: the lowest one from the chain's next nonce (`base`,
    /// as of the last snapshot) that no cheque still cashable holds. The lowest, not one past
    /// the highest, because the chain cashes an account's cheques in order: an expired cheque
    /// leaves a gap that would block every later one until something fills it.
    ///
    /// Limitation: this is per device. Two devices with the same phrase, both offline, can
    /// hand out the same number; whichever cheque is cashed second then bounces as already
    /// used. That is safe (nothing is paid twice) but one payee has to ask again.
    static func nextNonce(base: UInt64, issued: [Issued], now: UInt64) -> UInt64 {
        let held = Set(issued.filter { $0.nonce >= base && $0.expiresAt + expiryMargin > now }.map(\.nonce))
        var nonce = base
        while held.contains(nonce) { nonce += 1 }
        return nonce
    }
}

/// Who a cheque in a chat would pay: the address this device first saw for them.
struct ChequePayee: Equatable {
    let userId: String
    let name: String
    let address: String
    /// The relay now gives this different address for them. Nothing is signed to it until the
    /// person confirms the change.
    var changedTo: String?
}

/// What became of a cheque handed to the chain.
enum ChequeCashing: Equatable {
    case paid
    /// Submitted, not finalized yet: not a bounce.
    case pending
    case refused(String)
}

/// `GET /me/credits/deposit`: where to send TAO for credits, the address this account is credited
/// from, and its deposits. Pure: everything the Add credits page shows is worked out here.
struct DepositInfo: Decodable, Equatable {
    struct Deposit: Decodable, Equatable {
        let block: Int64
        /// 1e-9 TAO.
        let rao: Int64
        /// What it was credited at; nil until credited.
        let usd: Double?
        let creditedAt: Int64?
        /// Above the relay's review cap: a person grants it by hand.
        let held: Bool
        /// Stake, not TAO: its subnet and the alpha in 1e-9. `rao` is then its worth in TAO.
        var netuid: Int? = nil
        var alpha: Int64? = nil

        enum CodingKeys: String, CodingKey {
            case block, rao, usd, held, netuid, alpha
            case creditedAt = "credited_at"
        }

        enum Status: String {
            case waiting = "Waiting for the network"
            case credited = "Credited"
            case held = "Held for review"
        }

        var status: Status { creditedAt != nil ? .credited : held ? .held : .waiting }
        var tao: String { DepositInfo.tao(rao: rao) }
        /// What was sent: "0.03 τ", or "40 α · Subnet 64" for stake.
        var sent: String {
            guard let netuid, let alpha else { return tao }
            return "\(DepositInfo.amount(rao: alpha)) α · Subnet \(netuid)"
        }
    }

    let address: String
    /// `address` is this account's own: whatever arrives there is credited, whoever sent it.
    /// Absent from an older relay, whose one address credits by linked sender.
    var personal: Bool? = nil
    /// The address this account linked, or nil.
    let linked: String?
    /// Newest first.
    let deposits: [Deposit]
    /// A quote at most a minute old; nil while the relay has no price.
    let taoUsd: Double?

    enum CodingKeys: String, CodingKey {
        case address, personal, linked, deposits
        case taoUsd = "tao_usd"
    }

    /// Can a deposit sent now be credited? To an address of one's own, always; to the shared
    /// one, only from a linked wallet.
    var canReceive: Bool { personal == true || linked != nil }

    static let pollSeconds: Double = 5
    /// How long after the address was copied a deposit is looked for.
    static let copyWindow: TimeInterval = 180

    /// The quote, or nil when there is none or it is not a price.
    var price: Double? { taoUsd.flatMap { $0.isFinite && $0 > 0 ? $0 : nil } }

    static func tao(rao: Int64) -> String { walletFormatTao(rao: String(rao)) }
    /// "1.5" for 1_500_000_000: an amount with no unit and no rounding.
    static func amount(rao: Int64) -> String { String(tao(rao: rao).dropLast(2)) }
    static func dollars(_ usd: Double) -> String { String(format: "$%.2f", usd) }

    /// "≈ $9.26" for an amount in rao; nil with no price, never a guess.
    func usd(rao: Int64) -> String? {
        price.map { "≈ " + Self.dollars(Double(rao) / 1e9 * $0) }
    }

    /// "0.0324 τ": the TAO that `usd` buys at the quote.
    func tao(usd: Double) -> String? {
        price.map { String(format: "%.4f τ", usd / $0) }
    }

    /// Ask the relay again? Only while a deposit is waiting, or shortly after the address was
    /// copied (the person is probably sending now).
    func shouldPoll(copiedAt: Date?, now: Date) -> Bool {
        deposits.contains { $0.status == .waiting }
            || copiedAt.map { now.timeIntervalSince($0) < Self.copyWindow } == true
    }
}

/// One row of `GET /me/credits/deposit/subnets`: a subnet whose stake pays for credits.
struct DepositSubnet: Decodable, Equatable, Identifiable {
    let netuid: Int
    let name: String
    /// One alpha in TAO, at the pool's price.
    let priceTao: Double

    var id: Int { netuid }

    enum CodingKeys: String, CodingKey {
        case netuid, name
        case priceTao = "price_tao"
    }

    /// Does a search for `text` find this subnet? By name, or by number ("64", "sn64").
    func matches(_ text: String) -> Bool {
        let q = text.trimmingCharacters(in: .whitespaces).lowercased()
        return q.isEmpty || name.lowercased().contains(q) || "sn\(netuid)".contains(q) || "subnet \(netuid)".contains(q)
    }
}

/// `GET /me/credits/deposit/quote`: what an amount of stake would be credited as now.
struct DepositQuote: Decodable, Equatable {
    let tao: Double
    let usd: Double?
    /// A deposit of it would wait for a person: too large for its pool, or above the cap.
    let held: Bool
}

/// What a person pays with.
enum DepositAsset: Equatable {
    case tao
    case alpha(DepositSubnet)

    var symbol: String { self == .tao ? "τ" : "α" }
    var name: String {
        if case .alpha(let subnet) = self { return subnet.name }
        return "TAO"
    }
    /// "Send 1.5 τ" / "Send 40 α on subnet 64".
    func send(_ amount: String) -> String {
        if case .alpha(let subnet) = self { return "Send \(amount) α on subnet \(subnet.netuid)" }
        return "Send \(amount) τ"
    }
}

/// Keychain items for the wallet. The phrase syncs through iCloud Keychain; the Matrix store
/// key never leaves this device.
enum WalletVault {
    private static let service = "sh.arbos.ios.wallet"

    private static func query(user: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: "phrase:\(user)",
            kSecAttrSynchronizable as String: true,
        ]
    }

    static func phrase(user: String) -> String? {
        var q = query(user: user)
        q[kSecReturnData as String] = true
        q[kSecMatchLimit as String] = kSecMatchLimitOne
        var item: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &item) == errSecSuccess, let data = item as? Data else { return nil }
        return String(data: data, encoding: .utf8)
    }

    /// Add only: an existing phrase is never overwritten (it may be holding money).
    static func save(_ phrase: String, user: String) throws {
        var add = query(user: user)
        add[kSecValueData as String] = Data(phrase.utf8)
        add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlock
        let status = SecItemAdd(add as CFDictionary, nil)
        if status == errSecDuplicateItem, Self.phrase(user: user) == phrase { return }
        guard status == errSecSuccess else { throw Keychain.KeychainError.status(status) }
    }

    /// Forget a phrase this device made a moment ago and never showed, when another device's
    /// backup turned out to be there first. Only that exact phrase: anything else stored here
    /// may be holding money and is left alone.
    static func discard(unshown phrase: String, user: String) {
        guard Self.phrase(user: user) == phrase else { return }
        SecItemDelete(query(user: user) as CFDictionary)
    }

    /// The random key that encrypts this device's Matrix store, made once.
    static func storeKey(device: String) -> String? {
        let account = "matrix-store:\(device)"
        if let data = Keychain.loadData(account: account) { return String(data: data, encoding: .utf8) }
        var bytes = [UInt8](repeating: 0, count: 32)
        guard SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes) == errSecSuccess else { return nil }
        let key = Data(bytes).base64EncodedString()
        guard (try? Keychain.storeData(Data(key.utf8), account: account)) != nil else { return nil }
        return key
    }

    /// This device's Matrix store directory (excluded from backups: the keys in it are only
    /// good on this device). In the App Group's container, where the notification extension
    /// can read a message's key (`PreviewVault`); a store an earlier build kept in Application
    /// Support is moved there once, whole. Without the group, or if the move fails, the store
    /// stays where it was.
    static func storeDir(device: String) -> String {
        let fm = FileManager.default
        let old = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("matrix", isDirectory: true).appendingPathComponent(device, isDirectory: true)
        var dir = old
        if let root = PreviewVault.storeRoot {
            let shared = root.appendingPathComponent(device, isDirectory: true)
            try? fm.createDirectory(at: root, withIntermediateDirectories: true)
            let here = fm.fileExists(atPath: shared.path)
            if here || !fm.fileExists(atPath: old.path) || (try? fm.moveItem(at: old, to: shared)) != nil { dir = shared }
        }
        try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? dir.setResourceValues(values)
        return dir.path
    }
}

extension WalletError {
    /// The words for the person. UniFFI's own description is a debug dump
    /// (`ArbosFFI.WalletError.Invalid("…")`).
    var words: String {
        switch self {
        case .Invalid(let words), .Chain(let words): return words
        }
    }
}

/// What to show for a wallet failure.
func walletWords(_ error: Error) -> String {
    (error as? WalletError)?.words ?? error.localizedDescription
}

extension RelayAPI {
    /// `PUT /me/wallet`: people can pay this account by handle.
    /// `visible`: people with a direct chat can see the address (to pay by handle). A link made
    /// to pay for credits leaves it off, and the address stays private.
    func linkWallet(address: String, proof: String, visible: Bool = false) async throws {
        // Sent only when asked for: a relay from before the field refuses a body that has it.
        var body: [String: Any] = ["address": address, "proof": proof]
        if visible { body["visible"] = true }
        _ = try await request("PUT", "/me/wallet", body: body)
    }

    func unlinkWallet() async throws {
        _ = try await request("DELETE", "/me/wallet")
    }

    /// `GET /me/credits/deposit`, or nil when this relay takes no deposits (404). What the relay
    /// says is checked before any of it is shown: the address is one, no amount is negative.
    func deposits() async throws -> DepositInfo? {
        do {
            let info = try await decode(DepositInfo.self, "GET", "/me/credits/deposit")
            guard (try? walletCheckAddress(address: info.address)) == info.address,
                  info.deposits.allSatisfy({ $0.rao >= 0 }) else {
                throw RelayError(status: 0, message: "The relay returned an unreadable DepositInfo")
            }
            return info
        } catch let e as RelayError where e.status == 404 {
            return nil
        }
    }

    /// `GET /me/credits/deposit/subnets`; empty when this relay quotes no stake (404).
    func depositSubnets() async throws -> [DepositSubnet] {
        struct Reply: Decodable { let subnets: [DepositSubnet] }
        do {
            return try await decode(Reply.self, "GET", "/me/credits/deposit/subnets").subnets
                .filter { $0.netuid > 0 && $0.priceTao.isFinite && $0.priceTao > 0 }
        } catch let e as RelayError where e.status == 404 {
            return []
        }
    }

    /// `GET /me/credits/deposit/quote`: `alpha` in 1e-9.
    func depositQuote(netuid: Int, alpha: Int64) async throws -> DepositQuote {
        let quote = try await decode(DepositQuote.self, "GET", "/me/credits/deposit/quote?netuid=\(netuid)&alpha=\(alpha)")
        guard quote.tao.isFinite, quote.tao >= 0, quote.usd.map({ $0.isFinite && $0 >= 0 }) != false else {
            throw RelayError(status: 0, message: "The relay returned an unreadable DepositQuote")
        }
        return quote
    }

    /// Someone's linked address, or nil when they have not turned payments on.
    func wallet(of userId: String) async throws -> String? {
        do {
            return (try await json("GET", "/users/\(userId)/wallet") as? [String: Any])?["address"] as? String
        } catch let e as RelayError where e.status == 404 {
            return nil
        }
    }
}

extension AppModel {
    var walletPhrase: String? { user.flatMap { WalletVault.phrase(user: $0.id) } }

    var walletAddressValue: String? { walletPhrase.flatMap { try? walletAddress(phrase: $0) } }

    /// Where to send TAO for credits and this account's deposits; nil when the relay takes none.
    func loadDeposits() async throws -> DepositInfo? {
        #if DEBUG || ARBOS_FIXTURE
        if isFixture { return AppModel.fixtureDeposits }
        #endif
        return try await accountWork()?.api.deposits()
    }

    /// The subnets whose stake pays for credits; empty when only TAO does.
    func loadDepositSubnets() async throws -> [DepositSubnet] {
        #if DEBUG || ARBOS_FIXTURE
        if isFixture { return AppModel.fixtureDepositSubnets }
        #endif
        return try await accountWork()?.api.depositSubnets() ?? []
    }

    /// What `alpha` (1e-9) of a subnet's stake would be credited as now; nil when signed out.
    func depositQuote(_ subnet: DepositSubnet, alpha: Int64) async throws -> DepositQuote? {
        #if DEBUG || ARBOS_FIXTURE
        if isFixture {
            let tao = Double(alpha) / 1e9 * subnet.priceTao
            return DepositQuote(tao: tao, usd: tao * 308.52, held: tao > 25)
        }
        #endif
        return try await accountWork()?.api.depositQuote(netuid: subnet.netuid, alpha: alpha)
    }

    /// Right after the Matrix client starts. The phrase on this device opens (or, on the
    /// account's first device, sets up) the key backup. With no phrase: the first device makes
    /// one and shows it once; a later device asks for it — it never makes a second one.
    func ensureKeys(_ client: ArbosFFI.MatrixClient) async {
        guard let me = user else { return }
        let backup = await client.backup()
        if let phrase = WalletVault.phrase(user: me.id) {
            do {
                try await client.recover(passphrase: walletRecoveryPassphrase(phrase: phrase))
            } catch {
                walletPrompt = .restore
            }
        } else if backup == "off" {
            let phrase = walletNewPhrase()
            guard (try? WalletVault.save(phrase, user: me.id)) != nil else { return }
            do {
                try await client.recover(passphrase: walletRecoveryPassphrase(phrase: phrase))
                walletPrompt = .backup(phrase)
            } catch {
                // Another device set the backup up first: its phrase is the account's, not
                // this one. Showing this one would have the person write down the wrong words.
                WalletVault.discard(unshown: phrase, user: me.id)
                walletPrompt = .restore
            }
        } else if backup == "locked" {
            walletPrompt = .restore
        }
    }

    /// The phrase the person typed: it must open this account's backup before it is kept.
    /// Returns what went wrong, in words.
    func restoreWallet(_ typed: String) async -> String? {
        guard let me = user else { return "Sign in first." }
        guard let phrase = try? walletCheckPhrase(phrase: typed) else {
            return "That isn't a recovery phrase. Check each word."
        }
        // The phrase must open this account's backup before it is kept. A locked backup is
        // opened with it; one already open on this device is checked without changing anything
        // (`recover` would accept any phrase there). With no backup, or a state not yet known,
        // nothing can vouch for the phrase and it is not kept.
        guard let client = matrixClient else {
            return "This device can't check that phrase right now. Try again once your chats have loaded."
        }
        do {
            let passphrase = try walletRecoveryPassphrase(phrase: phrase)
            switch await client.backup() {
            case "locked": try await client.recover(passphrase: passphrase)
            case "on": try await client.checkPassphrase(passphrase: passphrase)
            default:
                return "This device can't check that phrase right now. Try again once your chats have loaded."
            }
        } catch {
            return "That phrase doesn't belong to this account."
        }
        do { try WalletVault.save(phrase, user: me.id) } catch { return "Couldn't save your recovery phrase. Something went wrong." }
        walletPrompt = nil
        // The keys are here now: read the people chats whose rows were locked again.
        for chat in nativeRooms.keys { openChannel(chat) }
        return nil
    }

    // MARK: Cheques

    // "-2": the first snapshot format had no anchor block; a file in it is never read.
    private static let snapshotFile = FileManager.default
        .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        .appendingPathComponent("tao-snapshot-2.json")

    /// The saved chain snapshot (signs and reads cheques offline), if any.
    var chequeSnapshot: String? {
        (try? Data(contentsOf: Self.snapshotFile)).flatMap { String(data: $0, encoding: .utf8) }
    }

    private func issuedCheques(_ address: String) -> [Wallet.Issued] {
        UserDefaults.standard.data(forKey: "walletIssued:\(address)")
            .flatMap { try? JSONDecoder().decode([Wallet.Issued].self, from: $0) } ?? []
    }

    private func setIssuedCheques(_ issued: [Wallet.Issued], _ address: String) {
        UserDefaults.standard.set(try? JSONEncoder().encode(issued), forKey: "walletIssued:\(address)")
    }

    /// Take a fresh snapshot while online: a new block to anchor cheques to, and the chain's
    /// next nonce for this address (which also retires every sent cheque below it).
    @discardableResult
    func refreshChequeSnapshot() async -> Bool {
        guard let address = walletAddressValue,
              let snap = try? await walletSnapshot(address: address) else { return false }
        // Application Support does not exist on a fresh install until something makes it.
        do {
            try FileManager.default.createDirectory(at: Self.snapshotFile.deletingLastPathComponent(),
                                                    withIntermediateDirectories: true)
            try Data(snap.json.utf8).write(to: Self.snapshotFile,
                                           options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        } catch {
            return false
        }
        UserDefaults.standard.set(String(snap.nonce), forKey: "walletChainNonce:\(address)")
        setIssuedCheques(issuedCheques(address).filter { $0.nonce >= snap.nonce }, address)
        return true
    }

    private func payeeKey(_ me: String, _ peer: String) -> String { "walletPayee:\(me):\(peer)" }

    /// Who a cheque in this DM would pay. The relay only says where their address is; this
    /// device remembers the first one it saw for each person, and a different one later is
    /// reported (`changedTo`), never silently used. Offline, the remembered address still works.
    func chequePayee(chatId: Id) async throws -> ChequePayee {
        guard draftDM?.id != chatId, let chat = peopleChat(chatId), let me = user,
              let peer = chat.humans.first(where: { $0.id != me.id }) else {
            throw WalletError.Invalid("Cheques go to one person, in a direct chat you've already started.")
        }
        let name = peer.name ?? "@\(peer.handle)"
        let key = payeeKey(me.id, peer.id)
        let pinned = UserDefaults.standard.string(forKey: key)
        let found: String?
        do {
            found = try await relay.wallet(of: peer.id)
        } catch {
            guard let pinned else {
                throw WalletError.Invalid("Couldn't look up their wallet. Try again when you're online.")
            }
            return ChequePayee(userId: peer.id, name: name, address: pinned)
        }
        guard let found, let address = try? walletCheckAddress(address: found) else {
            throw WalletError.Invalid("\(name) hasn't turned on payments yet.")
        }
        guard let pinned else {
            UserDefaults.standard.set(address, forKey: key)
            return ChequePayee(userId: peer.id, name: name, address: address)
        }
        return ChequePayee(userId: peer.id, name: name, address: pinned, changedTo: address == pinned ? nil : address)
    }

    /// The person confirmed that `payee` moved to the new address: remember that one instead.
    func acceptChangedPayee(_ payee: ChequePayee) -> ChequePayee {
        guard let me = user, let address = payee.changedTo else { return payee }
        UserDefaults.standard.set(address, forKey: payeeKey(me.id, payee.userId))
        return ChequePayee(userId: payee.userId, name: payee.name, address: address)
    }

    /// Sign a cheque to exactly `to` — the address the sheet showed for the other person in
    /// this DM — and send it there. Works offline for a few hours after a snapshot. Returns an
    /// error to show.
    func sendCheque(chatId: Id, amount: String, to: String) async -> String? {
        guard Wallet.chequesEnabled else { return "Cheques aren't available yet." }
        guard let phrase = walletPhrase, let address = walletAddressValue else { return "Set up your wallet first." }
        guard draftDM?.id != chatId, let chat = peopleChat(chatId), let me = user,
              let peer = chat.humans.first(where: { $0.id != me.id }) else {
            return "Cheques go to one person, in a direct chat."
        }
        guard UserDefaults.standard.string(forKey: payeeKey(me.id, peer.id)) == to else {
            return "Their address changed. Check it before you sign."
        }
        // A newer snapshot when online; the saved one otherwise (signing refuses a stale one).
        await refreshChequeSnapshot()
        guard let snapshot = chequeSnapshot,
              let base = UserDefaults.standard.string(forKey: "walletChainNonce:\(address)").flatMap({ UInt64($0) }) else {
            return "Go online once so this phone can sign cheques."
        }
        let issued = issuedCheques(address)
        let nonce = Wallet.nextNonce(base: base, issued: issued, now: UInt64(Date().timeIntervalSince1970))
        let cheque: WalletCheque
        do {
            cheque = try walletSignCheque(phrase: phrase, snapshotJson: snapshot, to: to, amount: amount, nonce: nonce)
        } catch {
            return walletWords(error)
        }
        guard cheque.to == to, cheque.from == address else { return "That cheque didn't come out right. Nothing was sent." }
        let id = newId()
        sendPeople(chatId: chatId, text: "Sent you a \(walletFormatTao(rao: cheque.rao)) cheque", replyTo: nil,
                   extraParts: [["id": "\(id)-cheque", "kind": "cheque", "cheque": cheque.bytes]])
        // The number is taken only now, with the cheque in the chat: a signature or a send that
        // failed above used nothing up.
        setIssuedCheques(issued + [Wallet.Issued(nonce: cheque.nonce, expiresAt: cheque.expiresAt)], address)
        return nil
    }

    /// Cash a cheque, or look again at one that was left pending.
    func cashCheque(_ bytes: String) async -> ChequeCashing {
        guard Wallet.chequesEnabled else { return .refused("Cheques aren't available yet.") }
        let defaults = UserDefaults.standard
        var pending = defaults.dictionary(forKey: "pendingCheques") as? [String: String] ?? [:]
        defer { defaults.set(pending, forKey: "pendingCheques") }
        do {
            switch try await walletCashCheque(bytes: bytes, since: pending[bytes].flatMap({ UInt64($0) })) {
            case .paid:
                pending[bytes] = nil
                defaults.set((defaults.stringArray(forKey: "cashedCheques") ?? []) + [bytes], forKey: "cashedCheques")
                return .paid
            case .pending(let since):
                pending[bytes] = String(since)
                return .pending
            }
        } catch let error as WalletError {
            // The network failing says nothing about the cheque: a pending one stays pending.
            if case .Chain = error { return pending[bytes] == nil ? .refused(error.words) : .pending }
            pending[bytes] = nil
            return .refused(error.words)
        } catch {
            return .refused(error.localizedDescription)
        }
    }

    /// The payer's account has moved past this cheque's number (as of the last snapshot): it
    /// was cashed, or that number went to something else. Only known for this device's address.
    func chequeNumberSpent(_ cheque: WalletCheque) -> Bool {
        UserDefaults.standard.string(forKey: "walletChainNonce:\(cheque.from)").flatMap({ UInt64($0) }).map { $0 > cheque.nonce } ?? false
    }

    func isCashed(_ bytes: String) -> Bool {
        (UserDefaults.standard.stringArray(forKey: "cashedCheques") ?? []).contains(bytes)
    }

    /// Submitted earlier and not yet seen finalized.
    func isChequePending(_ bytes: String) -> Bool {
        (UserDefaults.standard.dictionary(forKey: "pendingCheques") as? [String: String])?[bytes] != nil
    }
}

// MARK: Subnet registration card

extension AppModel {
    /// Where this phone stands with a registration card.
    enum RegistrationState: Equatable {
        case quoting
        /// The fee read from the chain and the most this phone will sign for (fee + 10%).
        case quoted(chatId: Id, SubnetRegistration, fee: UInt64, limit: UInt64)
        case paying
        case failed(String)
    }

    /// Register tapped: read the fee so the person approves a number, not a blank.
    func quoteRegistration(chatId: Id, approvalId: String, _ registration: SubnetRegistration) {
        guard registrations[approvalId] == nil else { return }
        guard walletPhrase != nil else {
            registrations[approvalId] = .failed("Set up your wallet first.")
            return
        }
        guard let work = accountWork() else { return }
        registrations[approvalId] = .quoting
        Task { @MainActor in
            do {
                guard let fee = UInt64(try await walletRegistrationFee(netuid: registration.netuid)) else {
                    throw WalletError.Chain("The chain gave no fee for that subnet.")
                }
                guard accountLifetime.accepts(work.owner) else { return }
                // 10% headroom: the fee moves every block, and the chain takes only the fee.
                let (limit, overflow) = fee.addingReportingOverflow(fee / 10)
                registrations[approvalId] = overflow ? .failed("That fee is not a real amount.")
                    : .quoted(chatId: chatId, registration, fee: fee, limit: limit)
            } catch {
                guard accountLifetime.accepts(work.owner) else { return }
                registrations[approvalId] = .failed(walletWords(error))
            }
        }
    }

    /// The price was confirmed: sign exactly this subnet, hotkey and limit, send it, and answer
    /// the card only when the chain has finalized it.
    func payRegistration(chatId: Id, approvalId: String, _ registration: SubnetRegistration, limit: UInt64) {
        guard case .quoted = registrations[approvalId], let phrase = walletPhrase, let work = accountWork() else { return }
        registrations[approvalId] = .paying
        Task { @MainActor in
            do {
                let bytes = try await walletSignRegistration(phrase: phrase, netuid: registration.netuid,
                                                             hotkey: registration.hotkey, limitRao: String(limit))
                var since: UInt64?
                // The signature is good for 64 blocks (~13 min); 150 looks at 6 s cover it.
                for _ in 0..<150 {
                    guard accountLifetime.accepts(work.owner) else { return }
                    switch try await walletCashCheque(bytes: bytes, since: since) {
                    case .paid(let block):
                        answerRegistrationCard(chatId: chatId, approvalId: approvalId, registration, limit: limit, block: block)
                        registrations[approvalId] = nil
                        return
                    case .pending(let s):
                        since = s
                        try await Task.sleep(nanoseconds: 6_000_000_000)
                    }
                }
                registrations[approvalId] = .failed("The chain hasn't confirmed it yet. Check your wallet before trying again.")
            } catch {
                guard accountLifetime.accepts(work.owner) else { return }
                registrations[approvalId] = .failed(walletWords(error))
            }
        }
    }
}
