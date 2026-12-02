// Wallet surfaces: the Settings page, the once-only phrase sheet, the restore sheet, the cheque
// card in a chat and the sheet that writes one. The model side is Sync/Wallet.swift.

import CoreImage.CIFilterBuiltins
import LocalAuthentication
import SwiftUI
import UIKit
import UniformTypeIdentifiers
import ArbosFFI

// MARK: Settings → Wallet

struct WalletPage: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.theme) private var theme
    @State private var balance: String?
    @State private var backup: String?
    @State private var showPhrase = false
    @State private var payable = UserDefaults.standard.bool(forKey: "walletPayable")
    @State private var error: UserError?
    @State private var errorDetailsOpen = false

    var body: some View {
        SettingsPage(title: "Wallet") {
            if let error {
                ErrorNote(id: "wallet-error", error: error, detailsOpen: $errorDetailsOpen)
            }
            if let address = model.walletAddressValue {
                SettingsGroup(footer: "Your TAO account on Bittensor. It works in any Bittensor wallet with the same recovery phrase.") {
                    SettingsValueRow("Balance", value: balance ?? "—")
                    SettingsValueRow("Address") {
                        Button {
                            UIPasteboard.general.string = address
                        } label: {
                            Text(Self.short(address)).font(.system(.body, design: .monospaced)).foregroundStyle(theme.accent)
                        }
                        .accessibilityLabel("Copy address")
                    }
                }
                // The link exists only so people can send cheques to a handle.
                if Wallet.chequesEnabled {
                    SettingsGroup(footer: "People you have a direct chat with can see your address and send you TAO cheques. Off: your address stays private.") {
                        Toggle("Get paid by @\(model.user?.login ?? "handle")", isOn: Binding(get: { payable }, set: setPayable))
                            .tint(theme.accent)
                            .padding(.horizontal, 16)
                            .frame(minHeight: SettingsRow.height)
                    }
                }
                SettingsGroup(footer: "The phrase opens your encrypted chats on a new device and controls your TAO. It is in your iCloud Keychain; anyone who sees it can take both.") {
                    SettingsValueRow("Chat history backup", value: Self.backupLabel(backup))
                    SettingsActionRow(title: showPhrase ? "Hide recovery phrase" : "Show recovery phrase") { showPhrase ? (showPhrase = false) : revealPhrase() }
                }
                if showPhrase, let phrase = model.walletPhrase {
                    PhraseGrid(phrase: phrase).padding(.horizontal, 16)
                }
            } else {
                SettingsGroup(footer: "This device doesn't have your recovery phrase yet.") {
                    SettingsActionRow(title: "Enter recovery phrase") { model.walletPrompt = .restore }
                }
            }
        }
        .task {
            if let address = model.walletAddressValue {
                balance = (try? await walletBalance(address: address)).map { walletFormatTao(rao: $0) }
                await model.refreshChequeSnapshot()
            }
            backup = await model.matrixClient?.backup()
        }
    }

    /// The phrase (and its Copy button) only appears to the phone's owner: Face ID, Touch ID or
    /// the passcode. A phone with no passcode cannot show it.
    private func revealPhrase() {
        error = nil
        let context = LAContext()
        guard context.canEvaluatePolicy(.deviceOwnerAuthentication, error: nil) else {
            error = UserError.refused("", "Set a passcode on this iPhone to see your recovery phrase.")
            return
        }
        Task {
            showPhrase = (try? await context.evaluatePolicy(.deviceOwnerAuthentication,
                                                            localizedReason: "Show your recovery phrase")) ?? false
        }
    }

    private func setPayable(_ on: Bool) {
        guard let phrase = model.walletPhrase, let me = model.user,
              let address = try? walletAddress(phrase: phrase) else { return }
        payable = on
        error = nil
        Task {
            do {
                if on {
                    try await model.relay.linkWallet(address: address, proof: walletLinkProof(phrase: phrase, userId: me.id), visible: true)
                } else {
                    try await model.relay.unlinkWallet()
                }
                UserDefaults.standard.set(on, forKey: "walletPayable")
            } catch {
                payable = !on
                self.error = UserError.classify("save that", error)
            }
        }
    }

    static func short(_ address: String) -> String {
        address.count > 12 ? "\(address.prefix(6))…\(address.suffix(6))" : address
    }

    static func backupLabel(_ state: String?) -> String {
        switch state {
        case "on": return "On"
        case "locked": return "Needs your phrase"
        case "off": return "Off"
        default: return "—"
        }
    }
}

// MARK: Settings → Credits → Add credits

/// Pay for credits with TAO or a subnet's stake (`crates/arbos-relay/src/deposits.rs`): what to
/// pay with, how much, what it buys, then where to send it. Credits are added once the network
/// has finalized the deposit, to whoever linked the wallet it came from.
/// Nothing here sends anything: the app moves none while `Wallet.chequesEnabled` is off.
struct DepositPage: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.theme) private var theme
    /// What the Credits page already loaded; nil loads here.
    @State var info: DepositInfo?
    @State private var subnets: [DepositSubnet] = []
    @State private var asset: DepositAsset = .tao
    @State private var amount = ""
    @State private var quote: DepositQuote?
    @State private var picking = false
    /// The send sheet: open since when, and how many deposits there were then.
    @State private var sendingSince: Date?
    @State private var depositsBefore = 0
    /// Rig (`ARBOS_DEPOSIT=credited`): the send sheet shows a credited deposit.
    @State private var rigCredited = false
    @State private var linking = false
    @State private var confirmUnlink = false
    @State private var error: UserError?
    @State private var errorDetailsOpen = false
    @FocusState private var typing: Bool

    static let unlinkConfirm = ConfirmSpec(
        title: "Unlink this wallet?",
        message: "Deposits sent from it will no longer be credited to you.",
        action: "Unlink")

    /// The amount typed, in 1e-9 of the asset; nil until it is a positive number.
    private var units: Int64? {
        (try? walletParseTao(amount: amount.replacingOccurrences(of: ",", with: "."))).flatMap { Int64($0) }.flatMap { $0 > 0 ? $0 : nil }
    }

    var body: some View {
        SettingsPage(title: "Add credits") {
            if let error {
                ErrorNote(id: "deposit-error", error: error, detailsOpen: $errorDetailsOpen, onTryAgain: { Task { await load() } })
            }
            if let info {
                entry(info)
                wallet(info)
                if !info.deposits.isEmpty {
                    SettingsGroup(header: "Recent") {
                        ForEach(Array(info.deposits.enumerated()), id: \.offset) { _, deposit in
                            PaneRow(title: deposit.sent, subtitle: deposit.status.rawValue, value: deposit.usd.map(DepositInfo.dollars))
                                .accessibilityElement(children: .combine)
                        }
                    }
                    .accessibilityIdentifier("deposit-list")
                    // `ARBOS_SETTINGS_SCROLL=deposits` lands here (rig).
                    .id("deposits")
                }
            } else if error == nil {
                ProgressView().frame(maxWidth: .infinity).padding(.top, 80)
            }
        }
        .scrollDismissesKeyboard(.interactively)
        .confirm(Self.unlinkConfirm, isPresented: $confirmUnlink, perform: unlink)
        .sheet(isPresented: $picking) {
            DepositAssetSheet(subnets: subnets, asset: $asset).environment(\.theme, theme)
        }
        .sheet(isPresented: Binding(get: { sendingSince != nil }, set: { if !$0 { sendingSince = nil } })) {
            if let info {
                DepositSendSheet(info: info, asset: asset, amount: units.map(DepositInfo.amount(rao:)) ?? "0", worth: worth(info),
                                 arrived: rigCredited ? info.deposits.first { $0.status == .credited }
                                     : info.deposits.count > depositsBefore ? info.deposits.first : nil)
                    .environment(\.theme, theme)
            }
        }
        .task {
            subnets = (try? await model.loadDepositSubnets()) ?? []
            rig()
        }
        // The quote for stake: asked for once the typing pauses, dropped when the amount changes.
        .task(id: [asset.name, amount]) {
            quote = nil
            guard case .alpha(let subnet) = asset, let units else { return }
            try? await Task.sleep(for: .milliseconds(350))
            guard !Task.isCancelled else { return }
            quote = try? await model.depositQuote(subnet, alpha: units)
        }
        // The poll: restarted when the send sheet opens or a deposit starts or stops waiting,
        // and cancelled by SwiftUI the moment the page leaves the screen.
        .task(id: [sendingSince?.timeIntervalSince1970 ?? 0, info?.deposits.contains { $0.status == .waiting } == true ? 1 : 0]) {
            if info == nil { await load() }
            while info?.shouldPoll(copiedAt: sendingSince, now: Date()) == true {
                try? await Task.sleep(for: .seconds(DepositInfo.pollSeconds))
                guard !Task.isCancelled else { return }
                await load()
            }
        }
    }

    /// Rig: land in the state `ARBOS_DEPOSIT` names (a shot of each step).
    private func rig() {
        guard let state = DebugHooks.deposit else { return }
        if state == "tao" { amount = "1.5" }
        if ["alpha", "send", "arrived"].contains(state), let subnet = subnets.first {
            asset = .alpha(subnet)
            amount = "40"
        }
        if state == "pick" { picking = true }
        if ["send", "arrived", "credited"].contains(state) {
            depositsBefore = state == "send" ? .max : 0
            rigCredited = state == "credited"
            sendingSince = Date()
        }
    }

    /// "≈ $9.26 in credits" for what is typed; before that, the rate. Never a guess: with no
    /// price it says so.
    private func worth(_ info: DepositInfo) -> String {
        switch asset {
        case .tao:
            if let units, let usd = info.usd(rao: units) { return "\(usd) in credits" }
            return info.usd(rao: 1_000_000_000).map { "1 τ \($0)" } ?? "TAO's price isn't available right now"
        case .alpha(let subnet):
            if units != nil, let usd = quote?.usd { return "≈ \(DepositInfo.dollars(usd)) in credits" }
            return String(format: "1 α ≈ %.4f τ", subnet.priceTao)
        }
    }

    /// What to pay with, the amount, what it buys, and the way on. No card: the number is the page.
    private func entry(_ info: DepositInfo) -> some View {
        VStack(spacing: 0) {
            Button { typing = false; picking = true } label: {
                HStack(spacing: 6) {
                    Text(asset.name)
                    if case .alpha(let subnet) = asset {
                        Text("SN\(subnet.netuid)").foregroundStyle(theme.muted)
                    }
                    Image(systemName: "chevron.down").font(.system(size: 11, weight: .semibold)).foregroundStyle(theme.muted)
                }
                .font(theme.font(Theme.small, weight: .medium))
                .foregroundStyle(theme.text)
                .padding(.horizontal, 16)
                .frame(height: 36)
                .background(Capsule().fill(theme.card))
                .overlay(Capsule().strokeBorder(theme.separator, lineWidth: 0.5))
                .contentShape(Capsule())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Pay with \(asset.name)")
            .accessibilityIdentifier("deposit-asset")

            HStack(alignment: .firstTextBaseline, spacing: 8) {
                TextField("0", text: $amount)
                    .keyboardType(.decimalPad)
                    .focused($typing)
                    .multilineTextAlignment(.center)
                    .fixedSize()
                    .foregroundStyle(theme.text)
                    .accessibilityLabel("Amount in \(asset == .tao ? "TAO" : "alpha")")
                    .accessibilityIdentifier("deposit-amount")
                // The unit, half the number's size, as a currency sign sits by a price.
                Text(asset.symbol)
                    .font(.system(size: amount.count > 7 ? 22 : 30, weight: .medium, design: .rounded))
                    .foregroundStyle(theme.muted)
            }
            // Twelve characters fit at the smaller size on the narrowest iPhone.
            .font(.system(size: amount.count > 7 ? 40 : 60, weight: .semibold, design: .rounded))
            .onChange(of: amount) { _, typed in if typed.count > 12 { amount = String(typed.prefix(12)) } }
            .frame(maxWidth: .infinity, minHeight: 76)
            .contentShape(Rectangle())
            .onTapGesture { typing = true }
            .padding(.top, 28)

            Text(worth(info))
                .font(theme.font(Theme.body))
                .foregroundStyle(theme.muted)
                .contentTransition(.numericText())
                .animation(.snappy, value: worth(info))
                .padding(.top, 6)
                .accessibilityIdentifier("deposit-worth")

            if quote?.held == true {
                Text("A deposit this large is reviewed by a person before credits are added.")
                    .font(theme.font(Theme.tiny))
                    .foregroundStyle(theme.muted)
                    .multilineTextAlignment(.center)
                    .padding(.top, 10)
            }

            let ready = units != nil && info.linked != nil
            Button {
                typing = false
                depositsBefore = info.deposits.count
                sendingSince = Date()
            } label: {
                Text("Continue")
                    .font(theme.font(Theme.body, weight: .semibold))
                    .foregroundStyle(ready ? theme.bg : theme.muted)
                    .frame(maxWidth: .infinity, minHeight: 52)
                    .background(Capsule().fill(ready ? theme.text : theme.card))
                    .contentShape(Capsule())
                    .animation(.snappy, value: ready)
            }
            .buttonStyle(.plain)
            .disabled(!ready)
            .padding(.top, 28)
            .accessibilityIdentifier("deposit-continue")

            if info.linked == nil {
                Text("Link a wallet below to continue.")
                    .font(theme.font(Theme.tiny))
                    .foregroundStyle(theme.muted)
                    .padding(.top, 10)
            }
        }
        .padding(.horizontal, 20)
        .padding(.top, 8)
    }

    @ViewBuilder private func wallet(_ info: DepositInfo) -> some View {
        let exchange = "A deposit sent from an exchange can't be credited automatically."
        if let linked = info.linked {
            SettingsGroup(footer: "Send from this wallet and the deposit is credited to you. \(exchange)") {
                SettingsValueRow("Linked wallet", value: WalletPage.short(linked))
                SettingsActionRow(title: linking ? "Unlinking…" : "Unlink wallet", destructive: true, disabled: linking) { confirmUnlink = true }
                    .accessibilityIdentifier("deposit-unlink")
            }
        } else {
            SettingsGroup(footer: "A deposit is credited to whoever linked the wallet it was sent from, so link yours before you send. \(exchange)") {
                if model.walletPhrase != nil {
                    SettingsActionRow(title: linking ? "Linking…" : "Link my Arbos wallet", disabled: linking, action: link)
                        .accessibilityIdentifier("deposit-link")
                } else {
                    SettingsActionRow(title: "Enter recovery phrase") { model.walletPrompt = .restore }
                }
            }
        }
    }

    static func qr(_ text: String) -> UIImage? {
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(text.utf8)
        guard let output = filter.outputImage,
              let image = CIContext().createCGImage(output, from: output.extent) else { return nil }
        return UIImage(cgImage: image)
    }

    private func load() async {
        do {
            guard let fresh = try await model.loadDeposits() else {
                throw RelayError(status: 404, message: "deposits are not enabled")
            }
            // A deposit was just credited: the balance is out of date.
            let credited = { (i: DepositInfo?) in i?.deposits.filter { $0.status == .credited }.count ?? 0 }
            if info != nil, credited(fresh) != credited(info) { await model.refreshAccount() }
            if fresh != info { info = fresh }
            error = nil
        } catch {
            // Leaving the page cancels the request: not a failure to show.
            guard !Task.isCancelled else { return }
            self.error = UserError.classify("load your deposits", error)
        }
    }

    /// The Wallet page's link (`WalletPage.setPayable`), from here.
    private func link() {
        guard let phrase = model.walletPhrase, let me = model.user,
              let address = try? walletAddress(phrase: phrase) else { return }
        linking = true
        Task {
            do {
                try await model.relay.linkWallet(address: address, proof: walletLinkProof(phrase: phrase, userId: me.id))
                UserDefaults.standard.set(true, forKey: "walletPayable")
                await load()
            } catch {
                self.error = UserError.classify("link your wallet", error)
            }
            linking = false
        }
    }

    /// The Wallet page's unlink (`DELETE /me/wallet`), from here.
    private func unlink() {
        linking = true
        Task {
            do {
                try await model.relay.unlinkWallet()
                UserDefaults.standard.set(false, forKey: "walletPayable")
                await load()
            } catch {
                self.error = UserError.classify("unlink your wallet", error)
            }
            linking = false
        }
    }
}

/// A round badge for an asset row: τ, or the subnet's number.
private struct DepositBadge: View {
    @Environment(\.theme) private var theme
    let text: String

    var body: some View {
        Text(text)
            .font(.system(size: text.count > 2 ? 12 : 15, weight: .semibold, design: .rounded))
            .foregroundStyle(theme.text)
            .frame(width: 36, height: 36)
            .background(Circle().fill(theme.field))
    }
}

/// Pay with: TAO, or any subnet's stake, searched by name or number.
struct DepositAssetSheet: View {
    @Environment(\.theme) private var theme
    @Environment(\.dismiss) private var dismiss
    let subnets: [DepositSubnet]
    @Binding var asset: DepositAsset
    @State private var search = ""

    var body: some View {
        NavigationStack {
            List {
                if "tao".contains(search.lowercased()) || search.isEmpty {
                    row(.tao, badge: "τ", detail: "Bittensor")
                }
                let found = subnets.filter { $0.matches(search) }
                if !found.isEmpty {
                    Section("Subnet alpha") {
                        ForEach(found) { subnet in
                            row(.alpha(subnet), badge: "\(subnet.netuid)", detail: String(format: "%.4f τ", subnet.priceTao))
                        }
                    }
                }
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .background(theme.bg)
            .searchable(text: $search, placement: .navigationBarDrawer(displayMode: .always), prompt: "Search subnets")
            .navigationTitle("Pay with")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
        .tint(theme.accent)
    }

    private func row(_ choice: DepositAsset, badge: String, detail: String) -> some View {
        Button {
            Haptics.pick()
            asset = choice
            dismiss()
        } label: {
            HStack(spacing: 12) {
                DepositBadge(text: badge)
                VStack(alignment: .leading, spacing: 2) {
                    Text(choice.name).font(theme.font(Theme.body)).foregroundStyle(theme.text)
                    Text(detail).font(theme.font(Theme.tiny)).foregroundStyle(theme.muted)
                }
                Spacer()
                if choice == asset {
                    Image(systemName: "checkmark").font(.system(size: 15, weight: .semibold)).foregroundStyle(theme.accent)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .listRowBackground(theme.card)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(choice == asset ? .isSelected : [])
    }
}

/// Where to send it, and what became of it: the address, then the deposit arriving.
struct DepositSendSheet: View {
    @Environment(\.theme) private var theme
    @Environment(\.dismiss) private var dismiss
    let info: DepositInfo
    let asset: DepositAsset
    let amount: String
    let worth: String
    /// The deposit that came in while this sheet was open.
    let arrived: DepositInfo.Deposit?
    @State private var copied = false

    var body: some View {
        VStack(spacing: 0) {
            Text(asset.send(amount))
                .font(theme.font(22, weight: .semibold))
                .foregroundStyle(theme.text)
                .multilineTextAlignment(.center)
                .padding(.top, 36)
            Text(worth)
                .font(theme.font(Theme.small))
                .foregroundStyle(theme.muted)
                .padding(.top, 4)

            if let qr = DepositPage.qr(info.address) {
                // Black on white with its quiet zone, in either theme: what a scanner needs.
                Image(uiImage: qr).interpolation(.none).resizable().scaledToFit()
                    .frame(width: 200, height: 200)
                    .padding(14)
                    .background(RoundedRectangle(cornerRadius: 20, style: .continuous).fill(Color.white))
                    .padding(.top, 28)
                    .accessibilityLabel("QR code of the deposit address")
            }
            // The whole address, never shortened: this is where the money goes. Two even lines:
            // left to wrap, the text system hyphenates it, and an address has no hyphen.
            Button(action: copy) {
                VStack(spacing: 10) {
                    Text("\(info.address.prefix(info.address.count / 2))\n\(info.address.dropFirst(info.address.count / 2))")
                        .font(.system(.footnote, design: .monospaced)).foregroundStyle(theme.text)
                        .multilineTextAlignment(.center)
                        .accessibilityLabel("Deposit address")
                        .accessibilityValue(info.address)
                        .accessibilityIdentifier("deposit-address")
                    HStack(spacing: 6) {
                        Image(systemName: copied ? "checkmark" : "square.on.square")
                            .font(.system(size: 13, weight: .medium))
                            .contentTransition(.symbolEffect(.replace))
                        Text(copied ? "Copied" : "Copy address")
                    }
                    .font(theme.font(Theme.small, weight: .medium))
                    .foregroundStyle(copied ? theme.online : theme.accent)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .padding(.top, 20)
            .accessibilityLabel(copied ? "Copied" : "Copy deposit address")
            .accessibilityIdentifier("deposit-copy")

            Text(asset == .tao
                 ? "Send from your linked wallet, \(WalletPage.short(info.linked ?? ""))."
                 : "Use Transfer Stake from your linked wallet, \(WalletPage.short(info.linked ?? "")). Unstaking first would send TAO.")
                .font(theme.font(Theme.tiny))
                .foregroundStyle(theme.muted)
                .multilineTextAlignment(.center)
                .padding(.top, 20)

            Spacer(minLength: 20)

            status
                .font(theme.font(Theme.small, weight: .medium))
                .frame(maxWidth: .infinity, minHeight: 52)
                .background(Capsule().fill(theme.card))
                .overlay(Capsule().strokeBorder(theme.separator, lineWidth: 0.5))
                .animation(.snappy, value: arrived)
                .accessibilityElement(children: .combine)
                .accessibilityIdentifier("deposit-status")

            Button("Done") { dismiss() }
                .font(theme.font(Theme.body))
                .foregroundStyle(theme.accent)
                .frame(minHeight: 44)
                .padding(.top, 8)
        }
        .padding(.horizontal, 24)
        .padding(.bottom, 12)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(theme.bg.ignoresSafeArea())
        .presentationDetents([.large])
        .presentationDragIndicator(.visible)
        .onChange(of: arrived?.status) { _, now in if now == .credited { Haptics.send() } }
    }

    /// Nothing yet, seen on the network, credited, or held: one line, one mark.
    @ViewBuilder private var status: some View {
        switch arrived?.status {
        case nil:
            HStack(spacing: 10) {
                ProgressView()
                Text("Waiting for your deposit").foregroundStyle(theme.muted)
            }
        case .waiting:
            HStack(spacing: 10) {
                ProgressView()
                Text("Received. Adding credits").foregroundStyle(theme.text)
            }
        case .credited:
            HStack(spacing: 8) {
                Image(systemName: "checkmark.circle.fill").foregroundStyle(theme.online)
                Text("\(arrived?.usd.map(DepositInfo.dollars) ?? "Credits") added").foregroundStyle(theme.text)
            }
        case .held:
            HStack(spacing: 8) {
                Image(systemName: "clock").foregroundStyle(theme.muted)
                Text("Received. Held for review").foregroundStyle(theme.text)
            }
        }
    }

    private func copy() {
        UIPasteboard.general.string = info.address
        Haptics.pick()
        withAnimation(.snappy) { copied = true }
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(1.5))
            withAnimation(.snappy) { copied = false }
        }
    }
}

struct PhraseGrid: View {
    @Environment(\.theme) private var theme
    let phrase: String
    @State private var copied = false

    /// The phrase stays on this phone (no Universal Clipboard to a nearby Mac) and leaves the
    /// pasteboard after a minute, long enough to paste into a password manager.
    static func copyToPasteboard(_ phrase: String) {
        UIPasteboard.general.setItems([[UTType.utf8PlainText.identifier: phrase]],
                                      options: [.localOnly: true, .expirationDate: Date.now.addingTimeInterval(60)])
    }

    var body: some View {
        let words = phrase.split(separator: " ").map(String.init)
        VStack(spacing: 20) {
            // Sized to the words and centred, so the block and the Copy pill share one axis.
            Grid(alignment: .leading, horizontalSpacing: 10, verticalSpacing: 12) {
                ForEach(0..<(words.count + 1) / 2, id: \.self) { row in
                    GridRow {
                        word(row * 2, words, gap: 28)
                        word(row * 2 + 1, words, gap: 0)
                    }
                }
            }
            .frame(maxWidth: .infinity)
            Button(action: copy) {
                HStack(spacing: 6) {
                    Image(systemName: copied ? "checkmark" : "square.on.square")
                        .font(.system(size: 13, weight: .medium))
                        .contentTransition(.symbolEffect(.replace))
                    Text(copied ? "Copied" : "Copy")
                }
                .font(theme.font(Theme.small, weight: .medium))
                .foregroundStyle(copied ? theme.online : theme.muted)
                .frame(width: 112, height: 34)
                .background(Capsule().fill(theme.bg.opacity(0.6)))
                .overlay(Capsule().strokeBorder(theme.separator, lineWidth: 0.5))
                .contentShape(Capsule())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(copied ? "Copied" : "Copy recovery phrase")
            .accessibilityIdentifier("wallet-phrase-copy")
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 22)
        .background(RoundedRectangle(cornerRadius: 14, style: .continuous).fill(theme.card))
        .privacySensitive()
        .accessibilityIdentifier("wallet-phrase")
    }

    /// One numbered word as two grid cells: the number right-aligned in its own column.
    @ViewBuilder private func word(_ i: Int, _ words: [String], gap: CGFloat) -> some View {
        if i < words.count {
            Text("\(i + 1)").font(theme.font(Theme.small).monospacedDigit()).foregroundStyle(theme.muted)
                .gridColumnAlignment(.trailing)
            Text(words[i]).font(.system(.body, design: .monospaced)).foregroundStyle(theme.text)
                .padding(.trailing, gap)
        }
    }

    private func copy() {
        Self.copyToPasteboard(phrase)
        Haptics.pick()
        withAnimation(.snappy) { copied = true }
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(1.5))
            withAnimation(.snappy) { copied = false }
        }
    }
}

// MARK: The once-only sheets

struct WalletPromptSheet: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.theme) private var theme
    let prompt: WalletPrompt
    @State private var typed = ""
    @State private var error: UserError?
    @State private var working = false

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            switch prompt {
            case .backup(let phrase):
                SheetHeaderBar(title: "Your recovery phrase", leading: .none, action: "Done", onAction: { model.walletPrompt = nil })
                Text("These 12 words unlock your encrypted chats on any new device, and they're your TAO wallet. They're saved in your iCloud Keychain — write them down too, and never share them.")
                    .font(theme.font(Theme.body)).foregroundStyle(theme.muted)
                PhraseGrid(phrase: phrase)
            case .restore:
                SheetHeaderBar(title: "Unlock your chats", leading: .cancel, onLeading: { model.walletPrompt = nil },
                            action: working ? "…" : "Unlock", actionEnabled: !working && !typed.isEmpty, onAction: unlock)
                SheetErrorNote(id: "wallet-restore-error", local: error)
                Text("Your encrypted history is locked on this device. Enter the 12-word recovery phrase from your other device (Settings → Wallet).")
                    .font(theme.font(Theme.body)).foregroundStyle(theme.muted)
                TextField("twelve words…", text: $typed, axis: .vertical)
                    .lineLimit(3...4)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .font(.system(.body, design: .monospaced))
                    .controlFieldGrowing()
            }
            Spacer(minLength: 0)
        }
        .padding(20)
        .background(theme.bg)
        .interactiveDismissDisabled(prompt != .restore)
    }

    private func unlock() {
        working = true
        Task {
            error = await model.restoreWallet(typed).map { UserError.refused("", $0) }
            working = false
        }
    }
}

// MARK: Cheques in a chat

/// A cheque someone sent. Everything shown is read from the signed bytes, whose signature is
/// checked; the message's text is never trusted for the amount or the payee. A cheque is a
/// promise: the card says "not paid" until the chain has cashed it.
struct ChequeCard: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.theme) private var theme
    let bytes: String
    let mine: Bool
    @State private var cheque: WalletCheque?
    @State private var note: String?
    @State private var cashing = false
    @State private var cashed = false
    @State private var pending = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "signature").foregroundStyle(theme.accent)
                Text("TAO cheque").font(theme.font(Theme.small, weight: .medium)).foregroundStyle(theme.muted)
            }
            Text(cheque.map { walletFormatTao(rao: $0.rao) } ?? "—")
                .font(theme.font(28, weight: .semibold)).foregroundStyle(theme.text)
            if cashed {
                Label("Cashed", systemImage: "checkmark.circle.fill").font(theme.font(Theme.small)).foregroundStyle(theme.online)
            } else if pending {
                Label("Submitted · waiting for the chain", systemImage: "clock").font(theme.font(Theme.small)).foregroundStyle(theme.muted)
            } else if let note {
                Text(note).font(theme.font(Theme.small)).foregroundStyle(theme.muted)
            } else if let c = cheque, mine, model.chequeNumberSpent(c) {
                // The payer's side cannot tell which without searching the chain.
                Text("Cashed, or its number was used for another payment").font(theme.font(Theme.small)).foregroundStyle(theme.muted)
            } else if let c = cheque {
                let left = Self.timeLeft(expiresAt: c.expiresAt, now: Date())
                if Wallet.chequesEnabled, left != nil, !mine, c.to == model.walletAddressValue {
                    Button(cashing ? "Cashing…" : "Cash it") { cash() }
                        .buttonStyle(.borderedProminent).tint(theme.accent).disabled(cashing)
                }
                Text(left.map { "Not paid until \(mine ? "they cash it" : "cashed") · \($0)" } ?? "Expired · not paid")
                    .font(theme.font(Theme.small)).foregroundStyle(theme.muted)
            }
        }
        .padding(16)
        .frame(maxWidth: 280, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: Theme.bubbleRadius, style: .continuous).fill(theme.card))
        .overlay(RoundedRectangle(cornerRadius: Theme.bubbleRadius, style: .continuous).strokeBorder(theme.separator, lineWidth: 1))
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("cheque-card")
        .task { await read() }
    }

    /// "expires in ~5 h" / "expires in ~20 min", or nil once it has expired.
    static func timeLeft(expiresAt: UInt64, now: Date) -> String? {
        let seconds = Double(expiresAt) - now.timeIntervalSince1970
        guard seconds > 0 else { return nil }
        return seconds >= 3600 ? "expires in ~\(Int(seconds / 3600)) h" : "expires in ~\(max(1, Int(seconds / 60))) min"
    }

    private func read() async {
        cashed = model.isCashed(bytes)
        let decode = { model.chequeSnapshot.flatMap { try? walletReadCheque(snapshotJson: $0, bytes: bytes) } }
        cheque = decode()
        // No snapshot yet, or the cheque was signed under a runtime newer than the saved one
        // knows (its signature then doesn't check): take a new one and look again.
        if cheque == nil, await model.refreshChequeSnapshot() { cheque = decode() }
        guard cheque != nil else {
            note = model.chequeSnapshot == nil ? "Go online once to read cheques." : "This cheque can't be read."
            return
        }
        // Left pending by an earlier attempt (a timeout, the app closed): look again.
        if !cashed, model.isChequePending(bytes) {
            pending = true
            await settle()
        }
    }

    private func cash() {
        cashing = true
        Task {
            await settle()
            cashing = false
        }
    }

    private func settle() async {
        switch await model.cashCheque(bytes) {
        case .paid:
            cashed = true
            pending = false
        case .pending:
            pending = true
        case .refused(let why):
            note = "Can't cash: \(why)"
            pending = false
        }
    }
}

/// "+" → Send TAO in a direct chat.
struct SendChequeSheet: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.theme) private var theme
    @Environment(\.dismiss) private var dismiss
    let chatId: Id
    @State private var amount = ""
    @State private var payee: ChequePayee?
    @State private var error: UserError?
    @State private var sending = false
    @FocusState private var focused: Bool

    private var valid: Bool { (try? walletParseTao(amount: amount)) != nil }
    /// Nothing is signed until the address is on screen, and not while it is in question.
    private var signable: Bool { valid && !sending && payee != nil && payee?.changedTo == nil }

    var body: some View {
        VStack(spacing: 20) {
            SheetHeaderBar(title: "Send TAO", leading: .cancel, onLeading: { dismiss() },
                        action: sending ? "…" : "Sign", actionEnabled: signable, onAction: send)
            SheetErrorNote(id: "send-cheque-error", local: error)
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                TextField("0", text: $amount)
                    .keyboardType(.decimalPad)
                    .multilineTextAlignment(.trailing)
                    .font(theme.font(48, weight: .semibold))
                    .focused($focused)
                Text("τ").font(theme.font(32, weight: .medium)).foregroundStyle(theme.muted)
            }
            .padding(.horizontal, 32)
            if let payee {
                VStack(alignment: .leading, spacing: 6) {
                    Text("To \(payee.name)").font(theme.font(Theme.small, weight: .medium)).foregroundStyle(theme.muted)
                    // The whole address, never shortened: this is what gets signed.
                    Text(payee.address).font(.system(.footnote, design: .monospaced)).foregroundStyle(theme.text)
                        .textSelection(.enabled)
                        .accessibilityIdentifier("cheque-payee-address")
                    if let changed = payee.changedTo {
                        Label("\(payee.name)'s address changed", systemImage: "exclamationmark.triangle.fill")
                            .font(theme.font(Theme.small, weight: .medium)).foregroundStyle(theme.text)
                        Text("Above is the address this phone has always used for them. They now list a different one:")
                            .font(theme.font(Theme.small)).foregroundStyle(theme.muted)
                        Text(changed).font(.system(.footnote, design: .monospaced)).foregroundStyle(theme.text)
                            .textSelection(.enabled)
                        Text("Ask them, outside this app, whether they changed wallets before you pay the new address.")
                            .font(theme.font(Theme.small)).foregroundStyle(theme.muted)
                        Button("Address changed — use new address") { self.payee = model.acceptChangedPayee(payee) }
                            .buttonStyle(.bordered).tint(theme.accent)
                            .accessibilityIdentifier("cheque-payee-accept-change")
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(14)
                .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(theme.card))
            }
            Text("A cheque is signed on this phone and pays nothing until it is cashed. They have about 7 hours to cash it, while either of you is online.")
                .font(theme.font(Theme.small)).foregroundStyle(theme.muted).multilineTextAlignment(.center)
            Spacer(minLength: 0)
        }
        .padding(20)
        .background(theme.bg)
        .onAppear { focused = true }
        .task {
            do { payee = try await model.chequePayee(chatId: chatId) } catch { self.error = UserError.refused("", walletWords(error)) }
        }
    }

    private func send() {
        guard let to = payee?.address else { return }
        sending = true
        Task {
            error = await model.sendCheque(chatId: chatId, amount: amount, to: to).map { UserError.refused("", $0) }
            sending = false
            if error == nil { dismiss() }
        }
    }
}
