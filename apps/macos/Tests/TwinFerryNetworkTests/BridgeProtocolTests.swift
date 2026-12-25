import Foundation
import Testing
@testable import TwinFerryNetwork

@Test func handshakeDoesNotConsumeTargetBanner() throws {
    var wire = WireBuffer()
    wire.append(Data(#"{"ok":"#.utf8))
    #expect(try wire.takeReply() == nil)
    wire.append(Data("true}\n".utf8) + Data([0, 0, 11]) + Data("220 hello\r\n".utf8))
    #expect(try wire.takeReply()?.ok == true)
    #expect(try wire.takeStream() == .data(Data("220 hello\r\n".utf8)))
}

@Test func streamFramesPreserveBoundariesAndRejectMalformedEnd() throws {
    var wire = WireBuffer()
    let bytes = Data(repeating: 231, count: 16387)
    let frames = WireBuffer.streamData(bytes)
    #expect(frames.prefix(3) == Data([0, 64, 0]))
    wire.append(frames.prefix(2))
    #expect(try wire.takeStream() == nil)
    wire.append(frames.dropFirst(2))
    #expect(try wire.takeStream() == .data(Data(bytes.prefix(16384))))
    #expect(try wire.takeStream() == .data(Data(bytes.suffix(3))))
    wire.append(Data([1, 0, 0]))
    #expect(try wire.takeStream() == .end)
    for malformed in [[0, 0, 0], [0, 64, 1], [1, 0, 1], [1, 0, 0, 0], [2, 0, 0]] as [[UInt8]] {
        var invalid = WireBuffer()
        invalid.append(Data(malformed))
        #expect(throws: BridgeFailure.framing) { try invalid.takeStream() }
    }
}

@Test func refusalAndMalformedConfigurationDoNotImplyDirect() throws {
    var wire = WireBuffer()
    wire.append(Data("{\"ok\":false,\"code\":\"ERR_UNSUPPORTED\"}\n".utf8))
    #expect(throws: BridgeFailure.rejected("ERR_UNSUPPORTED")) { try wire.takeReply() }
    let parameters = try CoreFixture.sampleParameters()
    let valid = try BridgeConfiguration(parameters)
    #expect(valid.token == Data(repeating: 251, count: 32))
    for port in [-1, 0, 65536] {
        var invalid = parameters
        invalid["bridgePort"] = port
        #expect(throws: BridgeFailure.configuration) { try BridgeConfiguration(invalid) }
    }
    for token in ["", "not-base64", Data(repeating: 1, count: 31).base64EncodedString(),
                  Data(repeating: 2, count: 33).base64EncodedString(),
                  valid.token.base64EncodedString().replacingOccurrences(of: "+", with: "-")] {
        var invalid = parameters
        invalid["token"] = token
        #expect(throws: BridgeFailure.configuration) { try BridgeConfiguration(invalid) }
    }
    for certificate in [nil, "", "not-base64", Data([1, 2, 3]).base64EncodedString()] as [String?] {
        var invalid = parameters
        invalid["certificate"] = certificate
        #expect(throws: BridgeFailure.configuration) { try BridgeConfiguration(invalid) }
    }
}

@Test func streamPreservesDatagramBoundaries() throws {
    var wire = WireBuffer()
    wire.append(Data([0]))
    #expect(wire.takeFrame() == nil)
    wire.append(Data([0, 0, 3, 5]))
    #expect(wire.takeFrame() == Data())
    #expect(wire.takeFrame() == nil)
    wire.append(Data([7, 9, 0, 1, 11]))
    #expect(wire.takeFrame() == Data([5, 7, 9]))
    #expect(wire.takeFrame() == Data([11]))
    let payload = Data(repeating: 19, count: 65535)
    wire.append(try WireBuffer.frame(payload))
    #expect(wire.takeFrame() == payload)
    #expect(throws: BridgeFailure.framing) { try WireBuffer.frame(payload + Data([0])) }
}

@Test func fullLengthDNSFitsLocalHandshake() throws {
    let query = Data(repeating: 255, count: 65535)
    let request = BridgeRequest(.dns, destination: .init(host: "2001:db8::1", port: 53),
                                app: "org.example.client", transport: "tcp", query: query)
    let line = try request.line()
    #expect(line.count < 128 * 1024)
    let json = try #require(JSONSerialization.jsonObject(with: line) as? [String: Any])
    #expect(json["token"] == nil)
    #expect(json["certificate"] == nil)
    #expect(json["query"] as? String == query.base64EncodedString())
}

@Test func dnsFailurePreservesQuestionAndMinimalEDNSOnly() throws {
    let question = Data([13, 37, 1, 48, 0, 1, 0, 0, 0, 0, 0, 1, 1, 97, 0, 0, 28, 0, 1])
    let query = question + Data([0, 0, 41, 4, 208, 0, 0, 128, 0, 0, 4, 0, 12, 0, 0])
    let answer = try DNSExchange.serverFailure(for: query)
    #expect(answer.prefix(4) == Data([13, 37, 129, 146]))
    #expect(answer[4..<question.count] == question.dropFirst(4))
    #expect(answer.dropFirst(question.count) == Data([0, 0, 41, 2, 0, 0, 0, 128, 0, 0, 0]))
    #expect(throws: BridgeFailure.framing) { try DNSExchange.serverFailure(for: query.dropLast()) }
    var signed = query
    signed[question.count + 2] = 250
    #expect(throws: BridgeFailure.framing) { try DNSExchange.serverFailure(for: signed) }
}
