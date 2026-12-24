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
            if let snapshot {
                if (oldValue != nil && oldValue?.host.bootId != snapshot.host.bootId) || snapshot.timestamp > (summary?.point.timestamp ?? .min) {
                    summary = HostSummary(from: snapshot)
                }
            } else {
                summary = nil
            }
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
    @ObservationIgnored var detailRequest: Task<Void, Never>?
    var isRefreshingSnapshot: Bool { detailRequest != nil }
    @ObservationIgnored var historyRequests: [HistoryWindow: Task<Void, Never>] = [:]
    @ObservationIgnored var eventRequest: Task<Void, Never>?
    @ObservationIgnored var seed: Task<Void, Never>?
    @ObservationIgnored var streamAttempt: Task<Void, Error>?
    @ObservationIgnored var loadedWindow: HistoryWindow?
    @ObservationIgnored var watchdog: Task<Void, Never>?
    @ObservationIgnored var generation: UInt64 = 0
    // Machine sleep is not evidence that a remote agent stopped reporting.
    // Use the same awake-time clock for reconnects and outage notifications.
    @ObservationIgnored var lastSample: SuspendingClock.Instant?
    @ObservationIgnored var lastStreamTimestamp: Int64?
    @ObservationIgnored var previousFrameTimestamp: Int64?
    @ObservationIgnored var sampleInterval: Int? = 2
    @ObservationIgnored var observedInterval: Int?
    @ObservationIgnored var eventStoreId: String?
    @ObservationIgnored var eventHighWater: Int64?
    @ObservationIgnored var eventsSeeded = false
    @ObservationIgnored var liveLimit = 240
    @ObservationIgnored var recentWindows: [HistoryWindow] = []

    func cancelRequests() {
        generation &+= 1
        streamAttempt?.cancel()
        streamAttempt = nil
        previousFrameTimestamp = nil
        loadedWindow = nil
        detailRequest?.cancel()
        detailRequest = nil
        seed?.cancel()
        seed = nil
        watchdog?.cancel()
        watchdog = nil
        eventRequest?.cancel()
        eventRequest = nil
        historyRequests.values.forEach { $0.cancel() }
        historyRequests.removeAll()
    }

    func trimCharts() {
        liveLimit = 30
        loadedWindow = nil
        livePoints = Array(livePoints.suffix(liveLimit))
        streamedLivePoints = Array(streamedLivePoints.suffix(liveLimit))
        historyByWindow.removeAll()
        recentWindows.removeAll()
        historyRequests.values.forEach { $0.cancel() }
        historyRequests.removeAll()
    }

    private var sampleTimeout: Duration? {
        (sampleInterval ?? observedInterval).map { .seconds(max(10, $0 * 3)) }
    }

    /// The summary normally arrives one HTTP round trip before the details.
    public var detailsAreStale: Bool {
        guard status.isOnline, let point = summary?.point, let snapshot else { return false }
        if snapshot.processesScanned == false { return true }
        guard let sampleTimeout else { return false }
        return Duration.milliseconds(point.timestamp) - .milliseconds(snapshot.timestamp) > sampleTimeout
    }

    func sampleDeadline(since connectionStart: SuspendingClock.Instant) -> SuspendingClock.Instant? {
        // Old agents do not advertise cadence. Wait for a measured interval
        // before treating silence between samples as a failed sampler.
        guard let sampleTimeout else {
            // Still bound the wait for the first frame on a new connection.
            return previousFrameTimestamp == nil ? connectionStart + .seconds(10) : nil
        }
        return max(connectionStart, lastSample ?? connectionStart) + sampleTimeout
    }

    func resetSampleTimeline() {
        detailRequest?.cancel()
        detailRequest = nil
        historyRequests.values.forEach { $0.cancel() }
        historyRequests.removeAll()
        recentWindows.removeAll()
        loadedWindow = nil
        lastStreamTimestamp = nil
        previousFrameTimestamp = nil
        observedInterval = nil
        lastSample = nil
        livePoints = []
        streamedLivePoints = []
        historyByWindow = [:]
        snapshot = nil
    }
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

/// Only connection setup and short requests hold permits. Healthy long-lived
/// streams release theirs on the first frame.
@MainActor
private final class RequestGate {
    private var available = 8
    private var waiting: [CheckedContinuation<Void, Never>] = []

    func enter() async {
        if available > 0 { available -= 1; return }
        await withCheckedContinuation { waiting.append($0) }
    }

    func leave() {
        if waiting.isEmpty { available += 1 }
        else { waiting.removeFirst().resume() }
    }
}

@Observable
@MainActor
public final class FleetStore {
    public var hosts: [FleetHostConfig] = []
    public var states: [UUID: HostRuntimeState] = [:]
    public var selectedHostID: UUID? { didSet { updateViewer() } }
    public var selectedTab: MetricTab = .cpu { didSet { updateViewer() } }
    public var selectedWindow: HistoryWindow = .live
    public var showingEvents: Bool = false { didSet { updateViewer() } }
    public var isShowingDetails: Bool = false { didSet { updateViewer() } }
    @ObservationIgnored private var viewing: (host: FleetHostConfig, mode: FleetClient.Detail)?
    private let viewer = UUID()
    @ObservationIgnored private var sequence: UInt64 = 0
    private let connecting = RequestGate()
    private let loading = RequestGate()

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
        isShowingDetails = false
        for id in Array(states.keys) { stopStreaming(hostID: id) }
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
        let previous = hosts[idx]
        stopStreaming(hostID: host.id)
        if previous.address != host.address || previous.port != host.port {
            states[host.id] = HostRuntimeState()
            clearedBeforeMs.removeValue(forKey: host.id)
            persistClearedWatermarks()
        }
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
        guard let host = hosts.first(where: { $0.id == hostID && $0.enabled }),
              let state = states[hostID] else { return }
        let generation = state.generation
        let lastSample = state.lastSample
        await loading.enter()
        defer { loading.leave() }
        guard !Task.isCancelled, state.generation == generation,
              let health = try? await client.fetchHealth(host: host, token: tokenLoader(hostID) ?? ""),
              !Task.isCancelled, state.generation == generation else { return }
        state.agentVersion = health.version
        state.sampleInterval = health.sampleIntervalSecs.map { Int(min(86_400, max(1, $0))) }
        if health.status == "stale", lastSample == state.lastSample {
            markDisconnected(host: host, reason: "Agent is reachable but its samples are stale.")
        }
    }

    private func releaseViewer() {
        guard let old = viewing else { return }
        viewing = nil
        guard let state = states[old.host.id] else { return }
        state.detailRequest?.cancel()
        state.detailRequest = nil
        state.trimCharts()
        guard state.snapshot?.processesScanned != nil else { return }
        sequence &+= 1
        let token = tokenLoader(old.host.id) ?? ""
        Task { [client, viewer, sequence] in
            _ = try? await client.requestDetails(host: old.host, token: token, detail: .closed,
                                                 viewer: viewer, sequence: sequence, needsBody: false)
        }
    }

    private func updateViewer() {
        guard isShowingDetails, !showingEvents, let host = selectedHost,
              host.enabled, let state = states[host.id] else {
            releaseViewer()
            return
        }
        let mode: FleetClient.Detail = selectedTab == .network ? .network : .usage
        if let old = viewing, old.host == host, old.mode == mode { return }
        if viewing?.host != host {
            releaseViewer()
        } else {
            state.detailRequest?.cancel()
            state.detailRequest = nil
        }
        viewing = (host, mode)
        state.liveLimit = 240
        if state.summary != nil { refreshSnapshot(for: host.id) }
    }

    public func refreshSnapshot(for hostID: UUID) {
        guard let host = hosts.first(where: { $0.id == hostID && $0.enabled }) else { return }
        refreshSnapshot(host: host, token: tokenLoader(hostID) ?? "")
    }

    private func refreshSnapshot(host: FleetHostConfig, token: String, fullFrame: Bool = false) {
        guard let state = states[host.id], !state.isRefreshingSnapshot else { return }
        let generation = state.generation
        let bootID = state.snapshot?.host.bootId
        let modern = state.snapshot?.processesScanned != nil
        let mode = viewing?.host.id == host.id ? viewing?.mode ?? .usage : .usage
        sequence &+= 1
        state.detailRequest = Task { [sequence] in
            defer { if !Task.isCancelled { state.detailRequest = nil } }
            let reply: HostSnapshot?
            if modern {
                reply = try? await client.requestDetails(host: host, token: token, detail: mode,
                    viewer: viewer, sequence: sequence, needsBody: !fullFrame)
            } else {
                reply = try? await client.fetchSnapshot(host: host, token: token)
            }
            guard !Task.isCancelled, state.generation == generation, hosts.contains(host),
                  let reply, bootID == nil || reply.host.bootId == bootID,
                  state.snapshot == nil || state.snapshot?.host.bootId == reply.host.bootId,
                  reply.timestamp > (state.snapshot?.timestamp ?? .min) else { return }
            // A useful detail can lag the newest summary. The snapshot observer
            // advances summary and alert state only when the reply is newer.
            state.snapshot = reply
        }
    }

    public func refreshHistory(for hostID: UUID, window: HistoryWindow) async {
        guard let host = hosts.first(where: { $0.id == hostID && $0.enabled }),
              let state = states[hostID] else { return }
        if let pending = state.historyRequests[window] { return await pending.value }
        let generation = state.generation
        let task = Task {
            defer {
                if !Task.isCancelled, state.generation == generation { state.historyRequests[window] = nil }
            }
            await loading.enter()
            defer { loading.leave() }
            guard !Task.isCancelled, let resp = try? await client.fetchHistory(
                host: host, token: tokenLoader(hostID) ?? "", window: window
            ), !Task.isCancelled, state.generation == generation, hosts.contains(host) else { return }
            state.loadedWindow = window
            if window == .live {
                state.mergeLiveHistory(resp.points)
            } else {
                state.recentWindows.removeAll { $0 == window }
                state.recentWindows.append(window)
                if state.recentWindows.count > 2 {
                    state.historyByWindow[state.recentWindows.removeFirst()] = nil
                }
                state.historyByWindow[window] = resp.points
            }
        }
        state.historyRequests[window] = task
        await task.value
    }

    public func refreshEvents(for hostID: UUID) async {
        guard let host = hosts.first(where: { $0.id == hostID && $0.enabled }),
              let state = states[hostID] else { return }
        if let pending = state.eventRequest { return await pending.value }
        let generation = state.generation
        let task = Task {
            defer { if state.generation == generation { state.eventRequest = nil } }
            await loading.enter()
            defer { loading.leave() }
            let previousStore = state.eventStoreId
            guard !Task.isCancelled, let fetched = try? await client.fetchEventPage(
                host: host, token: tokenLoader(hostID) ?? "", limit: 80
            ), !Task.isCancelled, state.generation == generation, hosts.contains(host) else { return }
            // A live event can establish a replacement store during this request.
            guard previousStore == state.eventStoreId || fetched.storeId == state.eventStoreId else { return }
            mergeEvents(fetched.events, storeId: fetched.storeId, state: state, host: host, fromStream: false)
        }
        state.eventRequest = task
        await task.value
    }

    public func refreshAllEvents() async {
        await withTaskGroup(of: Void.self) { group in
            for host in hosts where host.enabled {
                group.addTask { await self.refreshEvents(for: host.id) }
            }
        }
    }

    private func mergeEvents(_ incoming: [FleetEvent], storeId: String?, state: HostRuntimeState,
                             host: FleetHostConfig, fromStream: Bool) {
        var known = Dictionary(state.events.map { ($0.id, $0.timestamp) }, uniquingKeysWith: max)
        let replaced: Bool
        if let storeId, let previous = state.eventStoreId {
            replaced = storeId != previous
        } else {
            // Legacy agents have no store ID. A reused ID or newer incident
            // below the cursor signals a reset, unlike a delayed older page.
            let newest = state.events.first?.timestamp ?? .min
            replaced = incoming.contains { event in
                if let timestamp = known[event.id] { return timestamp != event.timestamp }
                return event.id <= (state.eventHighWater ?? 0) && event.timestamp > newest
            }
        }
        state.eventStoreId = storeId
        if replaced {
            state.eventHighWater = nil
            state.events.removeAll()
            known.removeAll(keepingCapacity: true)
        }
        let watermark = state.eventHighWater
        var added: [FleetEvent] = []
        for event in incoming where known[event.id] == nil {
            known[event.id] = event.timestamp
            added.append(event)
            if (fromStream || state.eventsSeeded), event.id > (watermark ?? 0),
               event.kind != .alertResolved, event.timestamp > (clearedBeforeMs[host.id] ?? 0) {
                onNotification?(FleetNotificationPayload(
                    hostId: host.id, hostName: host.name, metricTab: metricTab(for: event.metric),
                    severity: event.severity, title: "\(host.name): \(event.title)", body: event.detail
                ))
            }
        }
        if !fromStream { state.eventsSeeded = true }
        // A live event can overtake a catch-up response. Only complete pages
        // advance the watermark. The visible list deduplicates newer arrivals.
        if !fromStream {
            state.eventHighWater = max(watermark ?? 0, incoming.map(\.id).max() ?? 0)
        }
        guard !added.isEmpty else { return }
        let sorted = (added + state.events).sorted {
            $0.timestamp == $1.timestamp ? $0.id > $1.id : $0.timestamp > $1.timestamp
        }
        if sorted.count > 100 {
            state.eventHighWater = max(state.eventHighWater ?? 0, sorted.dropFirst(100).map(\.id).max() ?? 0)
        }
        state.events = Array(sorted.prefix(100))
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
        let id = host.id
        guard let state = states[id] else { return }
        state.liveLimit = 30
        updateViewer()
        var token = tokenLoader(id) ?? ""
        streamTasks[id] = Task { [weak self] in
            var backoff: UInt64 = 1
            var startupDelays: [Duration] = host.isLocal && state.lastSample == nil
                ? [.milliseconds(10), .milliseconds(25), .milliseconds(50), .milliseconds(100), .milliseconds(200)] : []
            while !Task.isCancelled {
                guard let self, self.hosts.contains(host), host.enabled else { return }
                if !host.isLocal { await self.connecting.enter() }
                var held = !host.isLocal
                defer { if held { self.connecting.leave() } }
                guard !Task.isCancelled else { return }
                state.cancelRequests()
                self.watchSamples(state: state)
                var received = false
                var reason = "Connection closed"
                var unauthorized = false
                let attempt = Task { @MainActor [self] in
                    for try await msg in self.client.stream(host: host, token: token) {
                        if Task.isCancelled { return }
                        if held { self.connecting.leave(); held = false }
                        if !received {
                            received = true
                            startupDelays.removeAll()
                            state.seed = Task { [weak self] in
                                await self?.refreshHealth(for: id)
                                guard !Task.isCancelled else { return }
                                await self?.refreshEvents(for: id)
                                guard !Task.isCancelled, let self, self.viewing?.host.id == id,
                                      state.loadedWindow != self.selectedWindow else { return }
                                await self.refreshHistory(for: id, window: self.selectedWindow)
                            }
                        }
                        let previous = state.lastSample
                        self.handleStreamMessage(msg, for: host)
                        if state.lastSample != previous { backoff = 1 }
                        if self.viewing?.host.id == id {
                            switch msg {
                            case .snapshot:
                                self.refreshSnapshot(host: host, token: token, fullFrame: true)
                            case .summary:
                                self.refreshSnapshot(host: host, token: token)
                            case .event: break
                            }
                        }
                    }
                }
                state.streamAttempt = attempt
                do {
                    try await attempt.value
                } catch FleetClientError.unauthorized {
                    unauthorized = true
                } catch {
                    reason = error.localizedDescription
                }
                if held { self.connecting.leave(); held = false }
                guard !Task.isCancelled else { return }
                state.streamAttempt = nil
                state.watchdog?.cancel()
                if attempt.isCancelled { reason = "No new telemetry samples. Reconnecting…" }
                if unauthorized {
                    state.status = .unauthorized
                    token = self.tokenLoader(id) ?? ""
                    try? await Task.sleep(for: self.unauthorizedRetryDelay)
                } else if !startupDelays.isEmpty {
                    try? await Task.sleep(for: startupDelays.removeFirst())
                } else {
                    self.markDisconnected(host: host, reason: reason)
                    try? await Task.sleep(for: .seconds(backoff))
                    backoff = min(backoff * 2, 15)
                }
            }
        }
    }

    /// Keepalives, alerts, and a replayed initial snapshot do not advance sample time.
    private func watchSamples(state: HostRuntimeState) {
        let start = SuspendingClock.now
        state.watchdog?.cancel()
        state.watchdog = Task { [weak state] in
            while !Task.isCancelled, let state, let deadline = state.sampleDeadline(since: start) {
                do { try await Task.sleep(until: deadline, clock: .suspending) }
                catch { return }
                guard !Task.isCancelled else { return }
                if let current = state.sampleDeadline(since: start), SuspendingClock.now >= current {
                    // Return to the ordinary retry loop, preserving its backoff
                    // until a genuinely new sample has arrived.
                    state.streamAttempt?.cancel()
                    return
                }
            }
        }
    }

    private func stopStreaming(hostID: UUID) {
        if viewing?.host.id == hostID { releaseViewer() }
        streamTasks.removeValue(forKey: hostID)?.cancel()
        states[hostID]?.cancelRequests()
    }

    func handleStreamMessage(_ msg: StreamMessage, for host: FleetHostConfig) {
        let state = states[host.id] ?? {
            let state = HostRuntimeState()
            states[host.id] = state
            return state
        }()
        let point: HistoryPoint
        switch msg {
        case .snapshot(let snap):
            if let boot = state.snapshot?.host.bootId, boot != snap.host.bootId {
                state.resetSampleTimeline()
            }
            point = HistoryPoint(from: snap)
        case .summary(let summary):
            point = summary.point
        case .event(let event):
            mergeEvents([event], storeId: event.storeId, state: state, host: host, fromStream: true)
            return
        }

        let previous = state.previousFrameTimestamp
        state.previousFrameTimestamp = point.timestamp
        if let latest = state.lastStreamTimestamp, point.timestamp <= latest {
            // A replay cannot restore liveness. Two advancing frames below
            // the old watermark on one stream confirm a backward clock step.
            guard point.timestamp < latest, let previous, previous < point.timestamp else { return }
            state.resetSampleTimeline()
            state.previousFrameTimestamp = point.timestamp
        }
        if state.observedInterval == nil, let previous, previous < point.timestamp {
            let seconds = (Double(point.timestamp) - Double(previous)) / 1_000
            state.observedInterval = Int(min(86_400, max(1, seconds.rounded(.up))))
            if state.sampleInterval == nil, state.streamAttempt != nil {
                watchSamples(state: state)
            }
        }
        if case .snapshot(let snap) = msg, snap.timestamp > (state.snapshot?.timestamp ?? .min) {
            state.snapshot = snap
        } else if case .summary(let summary) = msg, point.timestamp > (state.summary?.point.timestamp ?? .min) {
            state.summary = summary
        }
        state.lastStreamTimestamp = point.timestamp
        state.lastSample = .now
        state.appendLivePoint(point, maxCount: state.liveLimit)
        if state.status != .online { state.status = .online }
        state.lastSeenAt = Date()
        offlineNotified.remove(host.id)
    }

    private func markDisconnected(host: FleetHostConfig, reason: String) {
        guard let state = states[host.id] else { return }
        state.status = .offline(reason)

        if !host.isLocal,
           let lastSample = state.lastSample,
           SuspendingClock.now - lastSample >= .seconds(25),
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
