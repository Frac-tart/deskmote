import Foundation
import Testing
@testable import MacRemoteHost

struct ElementsTests {
    private let area = CGRect(x: 100, y: -300, width: 1000, height: 600)

    @Test func filtersSizeAndVisibility() {
        let small = CGRect(x: 105, y: -290, width: 3.99, height: 10)
        let huge = CGRect(x: 100, y: -300, width: 1000, height: 361)
        let boundary = CGRect(x: 100, y: -300, width: 1000, height: 360)
        let outside = CGRect(x: 99, y: 305, width: 30, height: 30)
        let barelyVisible = CGRect(x: 91, y: 10, width: 10, height: 10)
        let visible = CGRect(x: 85, y: 10, width: 30, height: 10)
        #expect(ElementGeometry.targets([small, huge, outside, barelyVisible, visible], in: area) == [visible])
        #expect(ElementGeometry.usable(boundary, in: area))
    }

    @Test func keepsSmallerNestedTargetsAndRoundsCoordinates() {
        let outer = CGRect(x: 500, y: -10, width: 100, height: 40)
        let inner = CGRect(x: 510.04, y: -5.56, width: 18.06, height: 15.04)
        let overlap = CGRect(x: 525, y: -2, width: 12, height: 10)
        let duplicate = inner.offsetBy(dx: 0.002, dy: 0.002)
        let expected = CGRect(x: 510, y: -5.6, width: 18.1, height: 15)
        #expect(ElementGeometry.targets([outer, inner, overlap, duplicate], in: area) == [overlap, expected])
    }

    @Test func sortsByDistanceAndLimitsCount() {
        let center = CGRect(x: 598, y: -2, width: 4, height: 4)
        let left = center.offsetBy(dx: -5, dy: 0)
        let right = center.offsetBy(dx: 5, dy: 0)
        let frames = (0..<320).map { center.offsetBy(dx: CGFloat(50 + $0), dy: 0) }
        let targets = ElementGeometry.targets(frames.reversed() + [right, left, center], in: area)
        #expect(targets.count == 300)
        #expect(Array(targets.prefix(3)) == [center, left, right])
        #expect(targets.last == frames[296])
    }

    @Test func usesOriginalLineEndings() {
        let input = "一\r\n二\r三\n四"
        #expect(TextEditRules.lineEndings(input, matching: "x\r\ny") == "一\r\n二\r\n三\r\n四")
        #expect(TextEditRules.lineEndings(input, matching: "x\ry") == "一\r二\r三\r四")
        #expect(TextEditRules.lineEndings(input, matching: "x\ny") == "一\n二\n三\n四")
        #expect(TextEditRules.lineEndings(input, matching: "") == "一\n二\n三\n四")
        #expect(!TextEditRules.same("é", "e\u{301}"))
    }

    @Test func invalidatesStaleIDsAndAvoidsZeroAfterWrap() {
        var ids = TextEditRules.IDs()
        #expect(!ids.accepts(0))
        let first = ids.issue()
        #expect(first == 1)
        #expect(ids.accepts(first))
        let second = ids.issue()
        #expect(!ids.accepts(first))
        #expect(ids.accepts(second))
        ids.clear()
        #expect(!ids.accepts(second))
        #expect(ids.issue() == 3)

        var wrapping = TextEditRules.IDs(latest: .max - 1)
        #expect(wrapping.issue() == .max)
        #expect(wrapping.issue() == 1)
    }
}
