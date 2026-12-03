import XCTest
@testable import Arbos

/// Settings › Credits › Add credits: what `GET /me/credits/deposit` says, as the page words it.
final class DepositInfoTests: XCTestCase {
    private func info(_ deposits: String = "[]", taoUsd: String = "308.52") throws -> DepositInfo {
        let json = #"{"address":"5GrwvaEF5zXb26Fz9rcQpDWS57CtERHpNehXCPcNoHGKutQY","linked":null,"deposits":\#(deposits),"tao_usd":\#(taoUsd)}"#
        return try JSONDecoder().decode(DepositInfo.self, from: Data(json.utf8))
    }

    func testTheRelaysReplyDecodesAndEachDepositHasOneStatus() throws {
        let i = try info(#"""
        [{"block":3,"rao":30000000,"usd":null,"credited_at":null,"held":false},
         {"block":2,"rao":50000000,"usd":15.43,"credited_at":1764460800000,"held":false},
         {"block":1,"rao":25000000000,"usd":null,"credited_at":null,"held":true}]
        """#)
        XCTAssertNil(i.linked)
        XCTAssertEqual(i.deposits.map(\.status), [.waiting, .credited, .held])
        XCTAssertEqual(i.deposits.map(\.status.rawValue), ["Waiting for the network", "Credited", "Held for review"])
        XCTAssertEqual(i.deposits.map(\.tao), ["0.03 τ", "0.05 τ", "25 τ"])
        XCTAssertEqual(i.deposits[1].usd.map(DepositInfo.dollars), "$15.43")
    }

    func testRaoReadsAsTaoWithNoRounding() {
        XCTAssertEqual(DepositInfo.tao(rao: 0), "0 τ")
        XCTAssertEqual(DepositInfo.tao(rao: 1), "0.000000001 τ")
        XCTAssertEqual(DepositInfo.tao(rao: 1_500_000_000), "1.5 τ")
    }

    func testDollarsFollowTheQuoteBothWays() throws {
        let i = try info()
        XCTAssertEqual(i.usd(rao: 30_000_000), "≈ $9.26")
        XCTAssertEqual(i.usd(rao: 0), "≈ $0.00")
        XCTAssertEqual(i.tao(usd: 10), "0.0324 τ")
    }

    func testNoQuoteMeansNoDollarsNeverAGuess() throws {
        for quote in ["null", "0", "-5"] {
            let i = try info(taoUsd: quote)
            XCTAssertNil(i.price, quote)
            XCTAssertNil(i.usd(rao: 30_000_000), quote)
            XCTAssertNil(i.tao(usd: 10), quote)
        }
    }

    func testItPollsOnlyWhileADepositWaitsOrJustAfterACopy() throws {
        let now = Date(timeIntervalSince1970: 1_000_000)
        let waiting = #"[{"block":3,"rao":1,"usd":null,"credited_at":null,"held":false}]"#
        let settled = #"""
        [{"block":2,"rao":1,"usd":1,"credited_at":5,"held":false},
         {"block":1,"rao":1,"usd":null,"credited_at":null,"held":true}]
        """#
        XCTAssertTrue(try info(waiting).shouldPoll(copiedAt: nil, now: now))
        XCTAssertFalse(try info(settled).shouldPoll(copiedAt: nil, now: now))
        XCTAssertFalse(try info().shouldPoll(copiedAt: nil, now: now))
        XCTAssertTrue(try info().shouldPoll(copiedAt: now.addingTimeInterval(-179), now: now))
        XCTAssertFalse(try info().shouldPoll(copiedAt: now.addingTimeInterval(-180), now: now))
    }

    func testAStakeDepositSaysItsAlphaAndSubnetAndAnOlderRelaysReplyStillDecodes() throws {
        let i = try info(#"""
        [{"block":4,"rao":2340000000,"usd":721.94,"credited_at":1,"held":false,"netuid":64,"alpha":40000000000},
         {"block":3,"rao":30000000,"usd":null,"credited_at":null,"held":false,"netuid":null,"alpha":null},
         {"block":2,"rao":1500000000,"usd":null,"credited_at":null,"held":true}]
        """#)
        XCTAssertEqual(i.deposits.map(\.sent), ["40 α · Subnet 64", "0.03 τ", "1.5 τ"])
        XCTAssertEqual(DepositInfo.amount(rao: 1_500_000_000), "1.5")
    }

    func testAnAssetNamesWhatToSendAndASubnetIsFoundByNameOrNumber() throws {
        let chutes = try JSONDecoder().decode(DepositSubnet.self, from: Data(#"{"netuid":64,"name":"Chutes","symbol":"ش","price_tao":0.0585}"#.utf8))
        XCTAssertEqual(chutes.symbol, "ش")
        // An older relay sends no symbol.
        let plain = try JSONDecoder().decode(DepositSubnet.self, from: Data(#"{"netuid":64,"name":"Chutes","price_tao":0.0585}"#.utf8))
        XCTAssertNil(plain.symbol)
        XCTAssertEqual(DepositAsset.tao.send("1.5"), "Send 1.5 τ")
        XCTAssertEqual(DepositAsset.alpha(chutes).send("40"), "Send 40 α on subnet 64")
        XCTAssertEqual([DepositAsset.tao.symbol, DepositAsset.alpha(chutes).symbol], ["τ", "α"])
        for found in ["", "chu", "CHUTES", "6", "64", "sn64", "subnet 64", "ش"] { XCTAssertTrue(chutes.matches(found), found) }
        for missed in ["targon", "65", "4", "sn4x", "α"] { XCTAssertFalse(chutes.matches(missed), missed) }
    }

    func testAQuoteDecodesWithOrWithoutAPrice() throws {
        let decode = { (json: String) in try JSONDecoder().decode(DepositQuote.self, from: Data(json.utf8)) }
        XCTAssertEqual(try decode(#"{"tao":2.34,"usd":721.94,"held":false}"#), DepositQuote(tao: 2.34, usd: 721.94, held: false))
        XCTAssertEqual(try decode(#"{"tao":30,"usd":null,"held":true}"#), DepositQuote(tao: 30, usd: nil, held: true))
    }

    func testAnAddressOfOnesOwnNeedsNoLinkedWalletAndSaysSendFromAnywhere() throws {
        let own = try JSONDecoder().decode(DepositInfo.self, from: Data(#"{"address":"5GrwvaEF5zXb26Fz9rcQpDWS57CtERHpNehXCPcNoHGKutQY","personal":true,"linked":null,"deposits":[],"tao_usd":null}"#.utf8))
        XCTAssertTrue(own.canReceive)
        XCTAssertEqual(DepositSend.how(.tao, own), "This address is yours: send from any wallet or exchange.")
        XCTAssertTrue(DepositSend.how(.alpha(.init(netuid: 64, name: "Chutes", priceTao: 0.05)), own).hasSuffix("Use Transfer Stake: unstaking first would send TAO."))
        // An older relay's reply has no `personal`: the shared address, by linked sender.
        let shared = try info("[]")
        XCTAssertNil(shared.personal)
        XCTAssertFalse(shared.canReceive)
    }

    func testADepositLinksToItsTransactionOnTaoMarketCap() throws {
        let i = try info(#"""
        [{"block":9638328,"rao":1,"usd":null,"credited_at":null,"held":false,"extrinsic":9},
         {"block":9638297,"rao":1,"usd":null,"credited_at":null,"held":false,"extrinsic":28},
         {"block":3,"rao":1,"usd":null,"credited_at":null,"held":false}]
        """#)
        XCTAssertEqual(i.deposits.map { $0.explorer?.absoluteString }, [
            "https://taomarketcap.com/extrinsics/9638328-0009",
            "https://taomarketcap.com/extrinsics/9638297-0028",
            nil,
        ])
    }

    func testTheKeypadTypesAnAmountARaoCanHold() {
        let typed = { (keys: String) in keys.reduce("") { DepositKeypad.press(String($1), on: $0) } }
        XCTAssertEqual(typed("1.5"), "1.5")
        XCTAssertEqual(typed(".5"), "0.5")
        XCTAssertEqual(typed("007"), "7")
        XCTAssertEqual(typed("1..2.3"), "1.23")
        XCTAssertEqual(typed("12⌫⌫⌫"), "")
        // Nine decimals and no more: a tenth digit would be less than a rao.
        XCTAssertEqual(typed("0.1234567891"), "0.123456789")
        XCTAssertEqual(typed("1234567890123"), "123456789012")
    }

    func testUnlinkingAsksFirstAndSaysWhatStops() {
        let spec = DepositPage.unlinkConfirm
        XCTAssertEqual(spec.buttons, ["Unlink", "Cancel"])
        XCTAssertTrue(spec.destructive)
        XCTAssertTrue(spec.message?.contains("no longer be credited") == true)
    }
}
