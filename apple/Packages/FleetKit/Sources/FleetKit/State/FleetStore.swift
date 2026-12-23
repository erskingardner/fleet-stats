import Foundation
import Observation

@Observable
@MainActor
public final class HostRuntimeState {
    public var status: HostConnectionStatus = .connecting
    /// The last full details received. Older than `summary` unless this host is open in the popover.
    public var snapshot: HostSnapshot? {
        didSet {
            let nextOs = snapshot?.host.os
            if hostOs != nextOs { hostOs = nextOs }
            summary = snapshot.map(HostSummary.init(from:))
        }
    }
    /// The newest values, whichever kind of message brought them.
    public internal(set) var summary: HostSummary? {
        didSet {
            let nextAlerts = summary?.activeAlerts ?? []
            if activeAlerts != nextAlerts { activeAlerts = nextAlerts }
        }
    }
    /// Granular summary properties updated only when values change so host-list pills
    /// and fleet alert badges do not re-render on every 2s telemetry snapshot.
    public private(set) var hostOs: OsKind?
    public private(set) var activeAlerts: [ActiveAlert] = []
    public var livePoints: [HistoryPoint] = []
    public var historyByWindow: [HistoryWindow: [HistoryPoint]] = [:]
    public var events: [FleetEvent] = []
    public var alertConfig: AlertConfig?
    public var agentVersion: String?
    public var lastSeenAt: Date?
    @ObservationIgnored var isRefreshingSnapshot = false
    @ObservationIgnored private var streamedLivePoints: [HistoryPoint] = []

    public init() {}

    public var highestAlertSeverity: AlertSeverity? {
        if case .offline = status {
            return .critical
        }
        return activeAlerts.map(\.severity).max()
    }

    public func points(for window: HistoryWindow) -> [HistoryPoint] {
        if window == .live {
            return livePoints
        }
        return historyByWindow[window] ?? livePoints
    }

    func appendLivePoint(_ point: HistoryPoint, maxCount: Int = 240) {
        if streamedLivePoints.last?.timestamp != point.timestamp {
            streamedLivePoints.append(point)
            if streamedLivePoints.count > maxCount {
                streamedLivePoints.removeFirst(streamedLivePoints.count - maxCount)
            }
        }
        if livePoints.last?.timestamp != point.timestamp {
            livePoints.append(point)
            if livePoints.count > maxCount {
                livePoints.removeFirst(livePoints.count - maxCount)
            }
        }
    }

    /// Replaces any prior server backfill with `fetched` while preserving newer live-streamed
    /// samples so repeated downsampled history refreshes do not interleave shifted buckets.
    func mergeLiveHistory(_ fetched: [HistoryPoint], maxCount: Int = 240) {
        guard !fetched.isEmpty else { return }
        var merged: [HistoryPoint] = []
        merged.reserveCapacity(fetched.count + 4)
        for pt in fetched.sorted(by: { $0.timestamp < $1.timestamp }) {
            if merged.last?.timestamp == pt.timestamp {
                merged[merged.count - 1] = pt
            } else {
                merged.append(pt)
            }
        }
        if let lastFetchedTs = merged.last?.timestamp {
            for pt in streamedLivePoints where pt.timestamp >= lastFetchedTs {
                if pt.timestamp == merged.last?.timestamp {
                    merged[merged.count - 1] = pt
                } else {
                    merged.append(pt)
                }
            }
        }
        if merged.count > maxCount {
            merged.removeFirst(merged.count - maxCount)
        }
        livePoints = merged
    }
}

public struct FleetNotificationPayload: Sendable {
    public let hostId: UUID
    public let hostName: String
    public let metricTab: MetricTab
    public let severity: AlertSeverity
    public let title: String
    public let body: String
}

@Observable
@MainActor
public final class FleetStore {
    public var hosts: [FleetHostConfig] = []
    public var states: [UUID: HostRuntimeState] = [:]
    public var selectedHostID: UUID?
    public var selectedTab: MetricTab = .cpu
    public var selectedWindow: HistoryWindow = .live
    public var showingEvents: Bool = false
    /// While true, the selected host is asked for a full snapshot after every message it streams.
    public var isShowingDetails: Bool = false

    /// Per-host timestamp watermark (epoch ms); events at or before this are cleared/read.
    public var clearedBeforeMs: [UUID: Int64] = [:]
    /// Active alert keys (`hostId:alertId:triggeredAt`) dismissed by the user.
    public var dismissedActiveAlertKeys: Set<String> = []

    public var onNotification: (@Sendable (FleetNotificationPayload) -> Void)?

    private let client = FleetClient()
    private let tokenLoader: @Sendable (UUID) -> String?
    private let unauthorizedRetryDelay: Duration
    private var streamTasks: [UUID: Task<Void, Never>] = [:]
    private var offlineNotified: Set<UUID> = []
    private var seenEventIDs: [UUID: Set<Int64>] = [:]
    private let hostsDefaultsKey = "com.fleetstats.hosts.v1"
    private let clearedDefaultsKey = "com.fleetstats.clearedBeforeMs.v1"

    public convenience init() {
        self.init(
            loadSavedData: true,
            tokenLoader: KeychainStore.loadToken,
            unauthorizedRetryDelay: .seconds(10)
        )
    }

    init(
        loadSavedData: Bool,
        tokenLoader: @escaping @Sendable (UUID) -> String?,
        unauthorizedRetryDelay: Duration
    ) {
        self.tokenLoader = tokenLoader
        self.unauthorizedRetryDelay = unauthorizedRetryDelay
        if loadSavedData {
            loadSavedHosts()
            loadClearedWatermarks()
        }
    }

    public var localHost: FleetHostConfig? {
        hosts.first(where: \.isLocal) ?? hosts.first
    }

    public var localSummary: HostSummary? {
        guard let id = localHost?.id else { return nil }
        return states[id]?.summary
    }

    public var selectedHost: FleetHostConfig? {
        if let id = selectedHostID, let found = hosts.first(where: { $0.id == id }) {
            return found
        }
        return localHost
    }

    public var selectedState: HostRuntimeState? {
        guard let id = selectedHost?.id else { return nil }
        return states[id]
    }

    public func activeAlertKey(hostID: UUID, alert: ActiveAlert) -> String {
        "\(hostID.uuidString):\(alert.id):\(alert.triggeredAt)"
    }

    public func visibleActiveAlerts(for hostID: UUID) -> [ActiveAlert] {
        guard let alerts = states[hostID]?.activeAlerts else { return [] }
        return alerts.filter { !dismissedActiveAlertKeys.contains(activeAlertKey(hostID: hostID, alert: $0)) }
    }

    public func dismissActiveAlert(_ alert: ActiveAlert, for hostID: UUID) {
        dismissedActiveAlertKeys.insert(activeAlertKey(hostID: hostID, alert: alert))
    }

    public var totalActiveAlertCount: Int {
        hosts.reduce(0) { acc, host in
            guard let st = states[host.id] else { return acc }
            let activeCount = visibleActiveAlerts(for: host.id).count
            let unreadEvents = st.events.filter { ev in
                ev.kind != .alertResolved && ev.timestamp > (clearedBeforeMs[host.id] ?? 0)
            }.count
            let offlineCount = (!host.isLocal && !st.status.isOnline && st.lastSeenAt != nil) ? 1 : 0
            return acc + activeCount + unreadEvents + offlineCount
        }
    }

    public func incidents(includeCleared: Bool = false) -> [FleetIncidentItem] {
        var all: [FleetIncidentItem] = []
        for host in hosts {
            let watermark = clearedBeforeMs[host.id] ?? 0
            let hostEvents = states[host.id]?.events ?? []
            for ev in hostEvents {
                if !includeCleared && ev.timestamp <= watermark {
                    continue
                }
                all.append(FleetIncidentItem(
                    id: "\(host.id.uuidString)-\(ev.id)",
                    hostId: host.id,
                    hostName: host.name,
                    event: ev
                ))
            }
        }
        return all.sorted { $0.event.timestamp > $1.event.timestamp }
    }

    public var aggregatedIncidents: [FleetIncidentItem] {
        incidents(includeCleared: false)
    }

    /// Marks all current incidents & active alerts across the fleet (or a single host) as read/cleared.
    public func clearAlerts(for hostID: UUID? = nil) {
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000.0)
        let targetHosts = hostID.map { id in hosts.filter { $0.id == id } } ?? hosts
        for host in targetHosts {
            let maxEventTs = states[host.id]?.events.map(\.timestamp).max() ?? 0
            clearedBeforeMs[host.id] = max(nowMs, maxEventTs)
            if let alerts = states[host.id]?.activeAlerts {
                for alert in alerts {
                    dismissedActiveAlertKeys.insert(activeAlertKey(hostID: host.id, alert: alert))
                }
            }
        }
        persistClearedWatermarks()
    }

    public func ensureLocalHost(
        name: String,
        port: Int = 9470,
        token: String = "",
        startStream: Bool = true
    ) -> FleetHostConfig {
        let trimmedToken = token.trimmingCharacters(in: .whitespacesAndNewlines)
        if let idx = hosts.firstIndex(where: \.isLocal) {
            hosts[idx].port = port
            let existing = hosts[idx]
            if trimmedToken.isEmpty {
                KeychainStore.deleteToken(for: existing.id)
            } else {
                KeychainStore.saveToken(trimmedToken, for: existing.id)
            }
            if states[existing.id] == nil {
                states[existing.id] = HostRuntimeState()
            }
            if selectedHostID == nil {
                selectedHostID = existing.id
            }
            persistHosts()
            if startStream {
                startStreaming(host: existing)
            }
            return existing
        }

        let local = FleetHostConfig(
            name: name,
            address: "127.0.0.1",
            port: port,
            isLocal: true,
            enabled: true
        )
        hosts.insert(local, at: 0)
        states[local.id] = HostRuntimeState()
        if trimmedToken.isEmpty {
            KeychainStore.deleteToken(for: local.id)
        } else {
            KeychainStore.saveToken(trimmedToken, for: local.id)
        }
        selectedHostID = local.id
        persistHosts()
        if startStream {
            startStreaming(host: local)
        }
        return local
    }

    public func startAllStreams() {
        for host in hosts where host.enabled {
            if states[host.id] == nil {
                states[host.id] = HostRuntimeState()
            }
            startStreaming(host: host)
        }
    }

    public func stopAllStreams() {
        for (_, task) in streamTasks {
            task.cancel()
        }
        streamTasks.removeAll()
    }

    public func addHost(name: String, address: String, port: Int, token: String = "") -> FleetHostConfig {
        let host = FleetHostConfig(
            name: name,
            address: address,
            port: port,
            isLocal: false,
            enabled: true
        )
        hosts.append(host)
        states[host.id] = HostRuntimeState()
        let trimmedToken = token.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmedToken.isEmpty {
            KeychainStore.deleteToken(for: host.id)
        } else {
            KeychainStore.saveToken(trimmedToken, for: host.id)
        }
        persistHosts()
        startStreaming(host: host)
        return host
    }

    public func updateHost(_ host: FleetHostConfig, newToken: String? = nil, clearToken: Bool = false) {
        guard let idx = hosts.firstIndex(where: { $0.id == host.id }) else { return }
        hosts[idx] = host
        if clearToken {
            KeychainStore.deleteToken(for: host.id)
        } else if let newToken {
            let trimmed = newToken.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.isEmpty {
                KeychainStore.deleteToken(for: host.id)
            } else {
                KeychainStore.saveToken(trimmed, for: host.id)
            }
        }
        persistHosts()
        stopStreaming(hostID: host.id)
        if host.enabled {
            startStreaming(host: host)
        } else {
            states[host.id]?.status = .offline("Monitoring paused")
        }
    }

    public func removeHost(_ hostID: UUID) {
        guard let idx = hosts.firstIndex(where: { $0.id == hostID && !$0.isLocal }) else { return }
        stopStreaming(hostID: hostID)
        hosts.remove(at: idx)
        states.removeValue(forKey: hostID)
        KeychainStore.deleteToken(for: hostID)
        if selectedHostID == hostID {
            selectedHostID = localHost?.id
        }
        persistHosts()
    }

    public func testConnection(address: String, port: Int, token: String = "") async throws -> HealthResponse {
        let probe = FleetHostConfig(name: "Probe", address: address, port: port)
        return try await client.fetchHealth(host: probe, token: token)
    }

    public func refreshHealth(for hostID: UUID) async {
        guard let host = hosts.first(where: { $0.id == hostID }),
              let state = states[hostID] else { return }
        let token = tokenLoader(hostID) ?? ""
        if let health = try? await client.fetchHealth(host: host, token: token) {
            state.agentVersion = health.version
        }
    }

    /// Starts a request for full details and returns at once, so that a slow host cannot hold up
    /// alerts, history or anything else.
    public func refreshSnapshot(for hostID: UUID) {
        guard let host = hosts.first(where: { $0.id == hostID && $0.enabled }) else { return }
        refreshSnapshot(host: host, token: tokenLoader(hostID) ?? "")
    }

    private func refreshSnapshot(host: FleetHostConfig, token: String) {
        // A host that is slow to answer gets one request at a time.
        guard let state = states[host.id], !state.isRefreshingSnapshot else { return }
        state.isRefreshingSnapshot = true
        Task {
            defer { state.isRefreshingSnapshot = false }
            guard let snapshot = try? await client.fetchSnapshot(host: host, token: token),
                  // The stream may have delivered this snapshot already, or something newer.
                  snapshot.timestamp != state.snapshot?.timestamp,
                  snapshot.timestamp >= state.summary?.point.timestamp ?? 0 else { return }
            state.snapshot = snapshot
        }
    }

    public func refreshHistory(for hostID: UUID, window: HistoryWindow) async {
        guard let host = hosts.first(where: { $0.id == hostID }),
              let state = states[hostID] else { return }
        let token = tokenLoader(hostID) ?? ""
        do {
            let resp = try await client.fetchHistory(host: host, token: token, window: window)
            if window == .live {
                state.mergeLiveHistory(resp.points)
            } else {
                state.historyByWindow[window] = resp.points
            }
        } catch {
            // Keep existing cached chart data
        }
    }

    public func refreshEvents(for hostID: UUID) async {
        guard let host = hosts.first(where: { $0.id == hostID }),
              let state = states[hostID] else { return }
        let token = tokenLoader(hostID) ?? ""
        do {
            let fetched = try await client.fetchEvents(host: host, token: token, limit: 80)
            state.events = fetched
            seenEventIDs[hostID] = Set(fetched.map(\.id))
        } catch {
            // Keep existing cached events
        }
    }

    public func loadAlertConfig(for hostID: UUID) async -> AlertConfig? {
        guard let host = hosts.first(where: { $0.id == hostID }) else { return nil }
        let token = tokenLoader(hostID) ?? ""
        if let cfg = try? await client.fetchAlertConfig(host: host, token: token) {
            states[hostID]?.alertConfig = cfg
            return cfg
        }
        return states[hostID]?.alertConfig
    }

    public func saveAlertConfig(_ config: AlertConfig, for hostID: UUID) async throws {
        guard let host = hosts.first(where: { $0.id == hostID }) else { return }
        let token = tokenLoader(hostID) ?? ""
        let saved = try await client.updateAlertConfig(host: host, token: token, config: config)
        states[hostID]?.alertConfig = saved
    }

    public func selectNextHost(delta: Int) {
        guard !hosts.isEmpty else { return }
        let currentIdx = hosts.firstIndex(where: { $0.id == selectedHost?.id }) ?? 0
        let nextIdx = (currentIdx + delta + hosts.count) % hosts.count
        selectedHostID = hosts[nextIdx].id
    }

    private func startStreaming(host: FleetHostConfig) {
        stopStreaming(hostID: host.id)
        let hostID = host.id
        // Cache the token across ordinary network retries to avoid repeated Keychain IPC on
        // offline hosts; reload on 401 unauthorized so transient Keychain locks recover.
        var token = tokenLoader(hostID) ?? ""
        streamTasks[hostID] = Task { [weak self] in
            var backoffSecs: UInt64 = 1
            while !Task.isCancelled {
                guard let self else { return }
                guard let currentHost = self.hosts.first(where: { $0.id == hostID && $0.enabled }) else {
                    return
                }

                var retryDelay: Duration = .seconds(backoffSecs)
                var shouldAdvanceBackoff = true
                do {
                    var seedTask: Task<Void, Never>?
                    defer { seedTask?.cancel() }

                    do {
                        for try await msg in self.client.stream(host: currentHost, token: token) {
                            if Task.isCancelled { return }
                            backoffSecs = 1
                            // Seed agent version, recent history & events only after the stream connects,
                            // avoiding 3 doomed HTTP requests per reconnect tick on offline hosts.
                            if seedTask == nil {
                                seedTask = Task { [weak self] in
                                    await self?.refreshHealth(for: hostID)
                                    await self?.refreshHistory(for: hostID, window: .live)
                                    await self?.refreshEvents(for: hostID)
                                }
                            }
                            self.handleStreamMessage(msg, for: currentHost)
                            // Ask even after a full snapshot: an agent stops measuring each app's
                            // traffic once nobody asks.
                            if self.isShowingDetails, self.selectedHost?.id == hostID {
                                self.refreshSnapshot(host: currentHost, token: token)
                            }
                        }
                        // Stream ended cleanly; reconnect shortly
                        self.markDisconnected(host: currentHost, reason: "Connection closed")
                        retryDelay = .seconds(backoffSecs)
                    } catch FleetClientError.unauthorized {
                        self.states[hostID]?.status = .unauthorized
                        token = self.tokenLoader(hostID) ?? ""
                        retryDelay = self.unauthorizedRetryDelay
                        shouldAdvanceBackoff = false
                    } catch {
                        if Task.isCancelled { return }
                        self.markDisconnected(host: currentHost, reason: error.localizedDescription)
                        retryDelay = .seconds(backoffSecs)
                    }
                }

                try? await Task.sleep(for: retryDelay)
                if shouldAdvanceBackoff {
                    backoffSecs = min(backoffSecs * 2, 15)
                }
            }
        }
    }

    private func stopStreaming(hostID: UUID) {
        streamTasks[hostID]?.cancel()
        streamTasks.removeValue(forKey: hostID)
    }

    func handleStreamMessage(_ msg: StreamMessage, for host: FleetHostConfig) {
        let state = states[host.id] ?? {
            let s = HostRuntimeState()
            states[host.id] = s
            return s
        }()

        if state.status != .online {
            state.status = .online
        }
        state.lastSeenAt = Date()
        offlineNotified.remove(host.id)

        switch msg {
        case .snapshot(let snap):
            state.snapshot = snap
            state.appendLivePoint(HistoryPoint(from: snap))
        case .summary(let summary):
            state.summary = summary
            state.appendLivePoint(summary.point)
        case .event(let ev):
            var seen = seenEventIDs[host.id] ?? []
            if seen.insert(ev.id).inserted {
                seenEventIDs[host.id] = seen
                state.events.insert(ev, at: 0)
                if state.events.count > 100 {
                    state.events.removeLast(state.events.count - 100)
                }
                if ev.kind == .oomKill || ev.kind == .unexpectedReboot || ev.kind == .alertTriggered {
                    let tab = metricTab(for: ev.metric)
                    onNotification?(FleetNotificationPayload(
                        hostId: host.id,
                        hostName: host.name,
                        metricTab: tab,
                        severity: ev.severity,
                        title: "\(host.name): \(ev.title)",
                        body: ev.detail
                    ))
                }
            }
        }
    }

    private func markDisconnected(host: FleetHostConfig, reason: String) {
        guard let state = states[host.id] else { return }
        let wasOnlineBefore = state.lastSeenAt != nil
        state.status = .offline(reason)

        if !host.isLocal,
           wasOnlineBefore,
           let lastSeen = state.lastSeenAt,
           Date().timeIntervalSince(lastSeen) >= 25,
           !offlineNotified.contains(host.id) {
            offlineNotified.insert(host.id)
            onNotification?(FleetNotificationPayload(
                hostId: host.id,
                hostName: host.name,
                metricTab: .ram,
                severity: .critical,
                title: "\(host.name) Unreachable",
                body: "Lost connection to \(host.address):\(host.port). Check for crash or OOM reboot."
            ))
        }
    }

    private func metricTab(for metric: String?) -> MetricTab {
        switch metric {
        case "cpu": .cpu
        case "memory", "swap", "oom": .ram
        case "disk": .ssd
        case "network": .network
        default: .ram
        }
    }

    private func loadSavedHosts() {
        guard let data = UserDefaults.standard.data(forKey: hostsDefaultsKey),
              let decoded = try? JSONDecoder().decode([FleetHostConfig].self, from: data) else {
            return
        }
        hosts = decoded
        for host in hosts {
            states[host.id] = HostRuntimeState()
        }
        selectedHostID = localHost?.id
    }

    private func persistHosts() {
        if let data = try? JSONEncoder().encode(hosts) {
            UserDefaults.standard.set(data, forKey: hostsDefaultsKey)
        }
    }

    private func loadClearedWatermarks() {
        guard let raw = UserDefaults.standard.dictionary(forKey: clearedDefaultsKey) as? [String: Int64] else {
            return
        }
        var out: [UUID: Int64] = [:]
        for (k, v) in raw {
            if let id = UUID(uuidString: k) {
                out[id] = v
            }
        }
        clearedBeforeMs = out
    }

    private func persistClearedWatermarks() {
        var raw: [String: Int64] = [:]
        for (k, v) in clearedBeforeMs {
            raw[k.uuidString] = v
        }
        UserDefaults.standard.set(raw, forKey: clearedDefaultsKey)
    }
}
