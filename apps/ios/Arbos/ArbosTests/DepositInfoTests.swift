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

    func testUnlinkingAsksFirstAndSaysWhatStops() {
        let spec = DepositPage.unlinkConfirm
        XCTAssertEqual(spec.buttons, ["Unlink", "Cancel"])
        XCTAssertTrue(spec.destructive)
        XCTAssertTrue(spec.message?.contains("no longer be credited") == true)
    }
}
