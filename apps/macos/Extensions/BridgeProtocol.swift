import Foundation
import Security

enum BridgeFailure: LocalizedError, Equatable {
    case configuration, identity, framing, endpoint, timeout, closed, packet, settings
    case rejected(String)

    var errorDescription: String? {
        switch self {
        case .configuration: "Wataru 后台连接参数不可用，请重新启用接管。"
        case .identity: "本机桥的会话身份或协议不匹配，请重新启用接管。"
        case .framing: "Wataru 后台返回了不完整或无效的数据。"
        case .endpoint: "无法识别连接目标。"
        case .timeout: "Wataru 后台或 DNS 应答超时。"
        case .closed: "Wataru 后台已断开。"
        case .packet: "IP 包与隧道设置不符。"
        case .settings: "出口返回了无法应用的地址、路由、DNS 或 MTU。"
        case .rejected("ERR_POLICY_REJECT"): "分流规则拒绝了这个目标。"
        case .rejected("ERR_TUNNEL_CAPABILITY"): "出口不支持所需的隧道能力。请升级出口并启用相应功能。"
        case .rejected("ERR_TUN_DEVICE"): "Linux 出口虚拟接口未就绪，请检查占用、权限和双栈转发。"
        case .rejected("ERR_OUTSIDE"): "无法确认传输线路的路由排除项，未启用 TUN。"
        case .rejected("ERR_POLICY_DNS_ROUTE"): "隧道 DNS 与排除路由或强制直连规则冲突，请检查解析器地址。"
        case .rejected("ERR_POLICY_BYPASS_ROUTE"): "强制代理规则与防循环排除项冲突，请调整规则后重试。"
        case .rejected("ERR_POLICY"): "当前规则无法转换为 IP 路由；应用或域名规则请使用透明代理。"
        case .rejected(let code): "Wataru 后台无法建立通路（\(code)）。"
        }
    }
}

struct BridgeConfiguration: Sendable {
    let port: UInt16
    let token: Data
    let certificate: Data

    init(_ configuration: [String: Any]?) throws {
        guard let value = configuration?["bridgePort"] as? Int,
              let port = UInt16(exactly: value), port != 0,
              let encodedToken = configuration?["token"] as? String,
              let token = Data(base64Encoded: encodedToken), token.count == 32,
              token.base64EncodedString() == encodedToken,
              let encodedCertificate = configuration?["certificate"] as? String,
              let certificate = Data(base64Encoded: encodedCertificate),
              certificate.base64EncodedString() == encodedCertificate,
              SecCertificateCreateWithData(nil, certificate as CFData) != nil else {
            throw BridgeFailure.configuration
        }
        self.port = port
        self.token = token
        self.certificate = certificate
    }
}

struct Destination: Hashable, Sendable {
    let host: String
    let port: UInt16
}

struct BridgeRequest: Encodable, Sendable {
    enum Kind: String, Encodable { case tcp, udp, dns, ip, routes, probe }
    let kind: Kind
    let host: String?
    let port: UInt16?
    let domain: String?
    let app: String?
    let `protocol`: String?
    let query: Data?

    init(_ kind: Kind, destination: Destination? = nil,
         domain: String? = nil, app: String? = nil, transport: String? = nil, query: Data? = nil) {
        self.kind = kind
        host = destination?.host
        port = destination?.port
        self.domain = domain
        self.app = app
        self.protocol = transport
        self.query = query
    }

    func line() throws -> Data {
        // Base64 can be mostly "/". Escaping each slash would push a valid
        // 65535-byte DNS question over the bridge's 128 KiB handshake limit.
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        var result = try encoder.encode(self)
        result.append(10)
        return result
    }
}

struct BridgeReply: Decodable, Sendable, Equatable {
    let ok: Bool
    let code: String?
    let direct: Bool?
    let answer: Data?
    let mtu: Int?
    let includedRoutes: [String]?
    let excludedRoutes: [String]?
    let dnsServers: [String]?
}

/// A read may end inside the handshake or include the first application bytes.
struct WireBuffer {
    private(set) var bytes = Data()
    private var scanned = 0

    mutating func append(_ data: Data) { bytes.append(data) }

    mutating func takeReply() throws -> BridgeReply? {
        // A TUN route table may arrive over many reads. Scan each byte once.
        let delimiter = bytes.dropFirst(scanned).firstIndex(of: 10)
        let line = bytes[..<(delimiter ?? bytes.endIndex)]
        guard line.count <= 4 * 1024 * 1024 else { throw BridgeFailure.framing }
        guard delimiter != nil else {
            scanned = bytes.count
            return nil
        }
        scanned = 0
        let reply = try JSONDecoder().decode(BridgeReply.self, from: line)
        guard reply.ok else { throw BridgeFailure.rejected(reply.code ?? "ERR_BRIDGE") }
        bytes.removeFirst(line.count + 1)
        return reply
    }

    enum StreamFrame: Equatable {
        case data(Data), end
    }

    // TLS close_notify is not the TCP application's half-close. Preserve the
    // DATA / END boundary in both directions even on the last record.
    mutating func takeStream() throws -> StreamFrame? {
        guard bytes.count >= 3 else { return nil }
        let position = bytes.startIndex
        let length = Int(bytes[position + 1]) << 8 | Int(bytes[position + 2])
        switch bytes[position] {
        case 0 where (1...16384).contains(length):
            guard bytes.count >= length + 3 else { return nil }
            defer { bytes.removeFirst(length + 3) }
            return .data(Data(bytes.dropFirst(3).prefix(length)))
        case 1 where length == 0 && bytes.count == 3:
            bytes.removeFirst(3)
            return .end
        default: throw BridgeFailure.framing
        }
    }

    static func streamData(_ payload: Data) -> Data {
        var frames = Data()
        var remaining = payload
        while !remaining.isEmpty {
            let chunk = remaining.prefix(16384)
            frames.append(contentsOf: [0, UInt8(chunk.count >> 8), UInt8(truncatingIfNeeded: chunk.count)])
            frames.append(chunk)
            remaining.removeFirst(chunk.count)
        }
        return frames
    }

    mutating func takeFrame() -> Data? {
        guard bytes.count >= 2 else { return nil }
        let length = Int(bytes[bytes.startIndex]) << 8 | Int(bytes[bytes.startIndex + 1])
        guard bytes.count >= length + 2 else { return nil }
        defer { bytes.removeFirst(length + 2) }
        return Data(bytes.dropFirst(2).prefix(length))
    }

    static func frame(_ payload: Data) throws -> Data {
        guard let length = UInt16(exactly: payload.count) else { throw BridgeFailure.framing }
        var data = Data([UInt8(length >> 8), UInt8(truncatingIfNeeded: length)])
        data.append(payload)
        return data
    }
}
