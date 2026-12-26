import Foundation
import Network
import Observation

@MainActor @Observable
final class ConnectionCenter {
    private struct Cursor {
        var run: String
        var seq: Int
        var sampleTimeMs: Int
        var active: Set<String>
        var closed: Set<String>
        var suspended = false
    }

    private struct SocketRef {
        let socket: CenterSocket
        let startMs: Int
    }

    // 每个入口和栈使用各自的采样时钟，不能跨进程比较 performance.now()。
    @ObservationIgnored private var cursors: [String: Cursor] = [:]
    @ObservationIgnored private var records: [String: CenterRow] = [:]
    @ObservationIgnored private var closed: [String] = []
    @ObservationIgnored private var totals: [String: CenterApp] = [:]
    @ObservationIgnored private var archived = CenterSummary()
    @ObservationIgnored private var stack: CenterSession?
    @ObservationIgnored private var socketRefs: [String: SocketRef] = [:]
    @ObservationIgnored private var socketKeys: [CenterSocket: Set<String>] = [:]
    @ObservationIgnored private var linked: [String: Int] = [:]
    @ObservationIgnored private let lookup: ApplicationOwnerLookup?
    @ObservationIgnored private var ownerRequests: [String: ApplicationOwnerRequest] = [:]
    @ObservationIgnored private var lastPrune = Date.distantPast
    private var revision = 0
    private(set) var rates: [RateSample] = []

    init(trackOwners: Bool = true) {
        lookup = trackOwners ? ApplicationOwnerLookup() : nil
    }

    var rows: [CenterRow] {
        _ = revision
        return records.values.sorted {
            if $0.isActive != $1.isActive { return $0.isActive }
            return $0.openedAt != $1.openedAt ? $0.openedAt > $1.openedAt : $0.id < $1.id
        }
    }

    var applications: [CenterApp] {
        _ = revision
        var result = totals
        for row in records.values { result[row.appID, default: CenterApp(row)].include(row) }
        return result.values.sorted {
            if $0.activeCount != $1.activeCount { return $0.activeCount > $1.activeCount }
            return $0.name != $1.name ? $0.name < $1.name : $0.id < $1.id
        }
    }

    var summary: CenterSummary {
        _ = revision
        var result = archived
        for row in records.values { result.include(row) }
        return result
    }

    private func sampleRates() {
        let now = Int(ProcessInfo.processInfo.systemUptime * 1_000)
        if let last = rates.last, now - last.timeMs < 900 { return }
        rates.removeAll { now - $0.timeMs > 60_000 }
        let current = summary
        rates.append(RateSample(timeMs: now, upload: current.upload, download: current.download))
    }

    func reset() {
        lookup?.reconcile([]) { _ in }
        records.removeAll()
        closed.removeAll()
        totals.removeAll()
        archived = CenterSummary()
        rates.removeAll()
        cursors.removeAll()
        socketRefs.removeAll()
        socketKeys.removeAll()
        linked.removeAll()
        ownerRequests.removeAll()
        stack = nil
        revision &+= 1
    }

    func update(_ entries: [ProxyEntry]) {
        var changed = false
        let included = Set(entries.map(\.localTunID))
        for id in Array(cursors.keys) where !included.contains(id) {
            retire(id)
            changed = true
        }
        for entry in entries {
            let frame = entry.model.activity.frame
            let snapshot = entry.model.snapshot
            let id = entry.localTunID
            guard let runID = frame.runID, let metrics = frame.metrics,
                  runID == snapshot.runID, snapshot.state == .listening else {
                if snapshot.state == .unknown || snapshot.state == .loading || snapshot.state == .listening {
                    if let prior = cursors[id], !prior.suspended {
                        // 暂时缺样并不表示连接结束。同代恢复时继续累计，不能横跨缺口计算瞬时速率。
                        for key in prior.active {
                            ownerRequests[key] = nil
                            records[key]?.finish()
                            records[key]?.endReason = "状态待确认"
                        }
                        cursors[id]?.suspended = true
                        changed = true
                    }
                } else if cursors[id] != nil { retire(id); changed = true }
                continue
            }
            let run = Self.run(entry, runID)
            if let previous = cursors[id], previous.run != run { retire(id) }
            let previous = cursors[id]
            if let previous {
                if metrics.seq < previous.seq || (metrics.seq == previous.seq && !previous.suspended) { continue }
                if previous.suspended {
                    for key in previous.active {
                        records[key]?.isActive = true
                        records[key]?.endReason = nil
                    }
                }
            }
            let interval: Int? = previous.flatMap {
                !$0.suspended && $0.seq + 1 == metrics.seq && frame.rates.last?.upload != nil
                    ? metrics.sampleTimeMs - $0.sampleTimeMs : nil
            }
            var active = Set<String>()
            for tunnel in metrics.tunnels {
                let key = run + ":" + tunnel.id
                active.insert(key)
                capture(tunnel, entry: entry, run: run, key: key, at: frame.sampledAt, interval: interval, live: true)
            }
            var receipts = Set<String>()
            for tunnel in metrics.recentClosed ?? [] {
                let key = run + ":" + tunnel.id
                receipts.insert(key)
                guard previous?.closed.contains(key) != true, !active.contains(key), records[key]?.isActive != false else { continue }
                capture(tunnel, entry: entry, run: run, key: key, at: frame.sampledAt, interval: nil, live: false)
                if let opened = records[key]?.openedAt {
                    records[key]?.endedAt = opened.addingTimeInterval(Double(tunnel.elapsedMs) / 1_000)
                }
                if let event = entry.model.activity.recent.first(where: {
                    $0.runID == runID && $0.tunnelID == tunnel.id &&
                        ($0.kind == "tunnel.closed" || $0.kind == "tunnel.interrupted")
                }) {
                    records[key]?.endReason = event.code ?? event.message
                    records[key]?.stage = event.stage
                }
                finish(key)
            }
            if let previous {
                for key in previous.active.subtracting(active) { finish(key) }
            }
            cursors[id] = Cursor(run: run, seq: metrics.seq, sampleTimeMs: metrics.sampleTimeMs, active: active, closed: receipts)
            changed = true
        }
        if changed {
            refreshOwners()
            revision &+= 1
        }
        prune()
        sampleRates()
    }

    private static func run(_ entry: ProxyEntry, _ runID: String) -> String {
        "\(entry.localTunID):\(entry.model.snapshot.supervisorID ?? ""):\(runID)"
    }

    private func retire(_ id: String) {
        if let prior = cursors.removeValue(forKey: id) {
            for key in prior.active {
                if prior.suspended {
                    records[key]?.isActive = true
                    records[key]?.endReason = nil
                }
                finish(key)
            }
        }
    }

    private func finish(_ key: String) {
        guard records[key]?.isActive == true else { return }
        ownerRequests[key] = nil
        records[key]?.finish()
        closed.append(key)
        // 近期明细用于跨采样关联；淘汰前结转最终值，不重复累加每一帧。
        while closed.count > 512 {
            let oldest = closed.removeFirst()
            if let socket = socketRefs.removeValue(forKey: oldest)?.socket {
                socketKeys[socket]?.remove(oldest)
                if socketKeys[socket]?.isEmpty == true { socketKeys[socket] = nil }
            }
            linked[oldest] = nil
            if let row = records.removeValue(forKey: oldest) {
                totals[row.appID, default: CenterApp(row)].include(row)
                archived.include(row)
            }
        }
    }

    private func capture(_ tunnel: TunnelRow, entry: ProxyEntry, run: String, key: String,
                         at: Date, interval: Int?, live: Bool) {
        let model = entry.model
        let opened = ActivityFormat.timestamp(tunnel.openedAt)
        let existing = records[key]
        guard existing?.isActive != false else { return }
        var row = existing ?? CenterRow(
            id: key, entryID: entry.localTunID, entryName: entry.name, runID: model.snapshot.runID, tunnelID: tunnel.id,
            host: tunnel.host, port: tunnel.port, sourcePort: tunnel.peerPort, sourceIP: tunnel.peerHost,
            signingID: tunnel.app, ruleID: tunnel.ruleID,
            reason: tunnel.reason, routeID: tunnel.routeID, endpointID: tunnel.endpointID, openMs: tunnel.openMs,
            action: tunnel.action ?? "unknown", capture: tunnel.capture ?? model.config.capture.mode.rawValue, method: tunnel.protocol,
            openedAt: opened ?? at.addingTimeInterval(-Double(tunnel.elapsedMs) / 1_000), sampledAt: at
        )
        if existing == nil {
            if IPv4Address(row.host) != nil || IPv6Address(row.host) != nil { row.ip = row.host }
            row.realIP = tunnel.realIP ?? row.ip
            if model.snapshot.configRevision == model.record.configRevision {
                let config = model.record.current
                row.rule = tunnel.ruleLabel(config)
                if let index = config.policy.rules.firstIndex(where: { $0.id == tunnel.ruleID }) {
                    let rule = config.policy.rules[index]
                    row.rule = "\(rule.type.title) · \(rule.value)"
                    row.priority = index + 1
                    row.origin = "入口规则"
                }
                if tunnel.action == "proxy" {
                    row.route = tunnel.pathLabel(config)
                    row.carrier = tunnel.carrierLabel(config)
                    row.endpoint = config.endpoints.first(where: { $0.id == tunnel.endpointID })?.name
                    if live, tunnel.routeID == model.snapshot.routeID, let status = model.snapshot.transport,
                       status.session == .connected {
                        if status.route == .p2p { row.uuPath = "P2P" }
                        if status.route == .relay { row.uuPath = "TURN 中继" }
                    }
                }
            }
            if ["SOCKS5", "HTTP", "CONNECT"].contains(tunnel.protocol), tunnel.app == nil,
               tunnel.capture != "transparent",
               let peer = tunnel.peerPort, let listener = tunnel.localPort, model.snapshot.boundPort == listener {
                if live {
                    ownerRequests[key] = ApplicationOwnerRequest(
                        runID: run, tunnelID: tunnel.id, peerHost: tunnel.peerHost,
                        peerPort: peer, localHost: tunnel.localHost, localPort: listener,
                        openedAtMs: opened.map { Int(($0.timeIntervalSince1970 * 1000).rounded()) - tunnel.openMs }
                    )
                }
                if let opened, tunnel.protocol == "SOCKS5", tunnel.peerHost == "127.0.0.1", tunnel.localHost == "127.0.0.1" {
                    let socket = CenterSocket(run: run, listener: listener, peer: peer)
                    socketRefs[key] = SocketRef(socket: socket, startMs: Int((opened.timeIntervalSince1970 * 1_000).rounded()) - tunnel.openMs)
                    socketKeys[socket, default: []].insert(key)
                }
            }
        }
        row.sample(up: tunnel.upBytes, down: tunnel.downBytes, at: at, interval: existing == nil ? nil : interval)
        records[key] = row
        if let stack, let ref = socketRefs[key], linked[key] == nil {
            correlate(ref.socket, stack: stack)
        }
    }

    private func refreshOwners() {
        guard let lookup else { return }
        lookup.reconcile(Array(ownerRequests.values)) { [weak self] updates in
            guard let self else { return }
            for (id, request) in ownerRequests {
                guard let owner = updates[request.key], records[id]?.isActive == true,
                      records[id]?.isLocalTun == false else { continue }
                records[id]?.process = owner.process
                records[id]?.bundle = owner.bundle
                records[id]?.pid = owner.pid
                records[id]?.path = owner.processPath
                records[id]?.signingID = owner.signingID
                records[id]?.displayName = owner.appName
                records[id]?.parentBundle = owner.parentBundle
                records[id]?.originStatus = owner.originStatus
                revision &+= 1
            }
        }
    }

    func beginSession(_ session: UUID, settings: LocalTunSettings) {
        if let current = stack { endSession(current.id) }
        stack = CenterSession(id: session, settings: settings)
    }

    func updateRules(_ rules: [LocalTunRule]) { stack?.update(rules) }

    func endSession(_ session: UUID) {
        guard stack?.id == session else { return }
        for (key, row) in records where row.isLocalTun && row.entryID == nil { finish(key) }
        linked.removeAll()
        stack = nil
        revision &+= 1
    }

    func ingest(_ line: Data, session: UUID, entries: [ProxyEntry]) {
        guard let stack, stack.id == session,
              let event = try? JSONDecoder().decode(CenterEvent.self, from: line),
              ["decision", "origin", "result", "flow"].contains(event.event) else { return }
        let id = event.id
        var flow = stack.flows[id] ?? CenterFlow()
        if event.event == "decision", let source = event.sourceID, source != "recommended" {
            flow.subscription = entries.first?.model.entries?.subscriptions.sources.first { $0.id == source }?.draft.name
        }
        let receivedFlow = flow.sample != nil
        flow.receive(event, rules: stack.rules)
        if !receivedFlow, let listener = flow.sample?.proxyPort, let peer = flow.sample?.peerPort {
            let candidates = entries.filter {
                $0.model.snapshot.boundPort == listener && $0.model.snapshot.state == .listening
            }
            if candidates.count == 1, let entry = candidates.first, let run = entry.model.snapshot.runID {
                let socket = CenterSocket(run: Self.run(entry, run), listener: listener, peer: peer)
                flow.socket = socket
                stack.sockets[socket, default: []].insert(id)
            }
        }
        stack.flows[id] = flow
        if flow.needsProxy, let socket = flow.socket {
            correlate(socket, stack: stack)
        } else if flow.decision?.action == "reject", let origin = flow.origin,
                  let host = origin.host, let port = origin.port, flow.matchedID == nil {
            let key = "reject:\(session):\(id)"
            var row = CenterRow(id: key, host: host, port: port, action: "reject", capture: "localTun",
                                method: "TCP", openedAt: flow.seen, sampledAt: flow.seen)
            flow.decorate(&row, groups: stack.groups)
            row.stage = "分流"
            row.endedAt = flow.seen
            row.endReason = flow.decision?.reason
            stack.flows[id]?.matchedID = key
            records[key] = row
            finish(key)
            revision &+= 1
        } else if flow.decision?.action == "direct", let sample = flow.sample,
                  sample.proxyPort == nil, let port = sample.port, let host = flow.origin?.host ?? sample.realIP,
                  let opened = sample.openedAtMs, let at = sample.sampledAtMs {
            let key = "tun:\(session):\(id)"
            let existing = records[key]
            if existing == nil, flow.matchedID != nil { return }
            stack.flows[id]?.matchedID = key
            var row = existing ?? CenterRow(id: key, host: host, port: port, action: "direct", capture: "localTun",
                                            method: "TCP", openedAt: Date(timeIntervalSince1970: Double(opened) / 1_000),
                                            sampledAt: .distantPast)
            flow.decorate(&row, groups: stack.groups)
            let date = Date(timeIntervalSince1970: Double(at) / 1_000)
            if existing == nil || (date >= row.sampledAt && row.isActive && event.event == "flow") {
                let interval = existing == nil ? nil : Int((date.timeIntervalSince(row.sampledAt) * 1_000).rounded())
                row.sample(up: sample.upBytes ?? 0, down: sample.downBytes ?? 0, at: date, interval: interval)
            }
            records[key] = row
            if flow.closed {
                records[key]?.endedAt = date
                finish(key)
            }
            revision &+= 1
            sampleRates()
        }
        prune()
    }

    private func correlate(_ socket: CenterSocket, stack: CenterSession) {
        guard let ids = stack.sockets[socket], let keys = socketKeys[socket] else { return }
        for id in ids {
            guard var flow = stack.flows[id], flow.actualEntry != nil, flow.origin != nil else { continue }
            let matches = keys.compactMap { key -> String? in
                guard let ref = socketRefs[key], let row = records[key], flow.matches(row, startMs: ref.startMs),
                      linked[key] == nil || linked[key] == id else { return nil }
                return key
            }
            guard matches.count == 1, let key = matches.first, var row = records[key] else { continue }
            guard flow.matchedID == nil || flow.matchedID == key else { continue }
            ownerRequests[key] = nil
            linked[key] = id
            flow.matchedID = key
            stack.flows[id] = flow
            flow.decorate(&row, groups: stack.groups)
            records[key] = row
            revision &+= 1
        }
    }

    private func prune() {
        let now = Date.now
        guard now.timeIntervalSince(lastPrune) > 5, let stack else { return }
        lastPrune = now
        for (id, flow) in stack.flows where now.timeIntervalSince(flow.seen) > 60 {
            // 代理活动行只发布开始与结束，已匹配的原始归属随内核记录保留。
            if flow.decision?.action == "direct" { finish("tun:\(stack.id):\(id)") }
            stack.discard(id)
        }
    }
}
