import Foundation
import Testing

/// `bin/test-macos` 构建的内核、测试工具与公开证书。用其他方式运行测试时没有它们，需要真实进程的用例会停用或失败。
enum TestCore {
    private static let environment = ProcessInfo.processInfo.environment
    static let isAvailable = environment["TWINFERRY_TEST_CORE"] != nil

    /// 只信任公开证书的内核。
    static func path() throws -> String { try #require(environment["TWINFERRY_TEST_CORE"]) }

    static func lab() throws -> String { try #require(environment["TWINFERRY_TEST_LAB"]) }

    static func certificate(_ name: String) throws -> String {
        try #require(environment["TWINFERRY_TEST_FIXTURES"]) + "/" + name
    }
}
