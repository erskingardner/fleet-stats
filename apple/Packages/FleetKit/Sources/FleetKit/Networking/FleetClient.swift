import Foundation

public enum FleetClientError: Error, LocalizedError, Sendable {
    case invalidURL
    case insecureRemoteHost(String)
    case unauthorized
    case httpStatus(Int)
    case network(String)

    public var errorDescription: String? {
        switch self {
        case .invalidURL: "Invalid host address"
        case .insecureRemoteHost(let host):
            "Refusing to send bearer token over plaintext HTTP to '\(host)'. Use a Tailscale IP/MagicDNS host or https://."
        case .unauthorized: "Bearer token required or invalid (401)"
        case .httpStatus(let code): "HTTP error \(code)"
        case .network(let msg): msg
        }
    }
}

public final class FleetClient: Sendable {
    private let session: URLSession
    private let streamSession: URLSession

    public init() {
        let cfg = Self.makeSessionConfiguration(
            requestTimeout: 10,
            resourceTimeout: 20
        )
        self.session = URLSession(configuration: cfg)

        let scfg = Self.makeSessionConfiguration(
            requestTimeout: 45,
            resourceTimeout: 60 * 60 * 24
        )
        self.streamSession = URLSession(configuration: scfg)
    }

    public static func makeSessionConfiguration(
        requestTimeout: TimeInterval,
        resourceTimeout: TimeInterval
    ) -> URLSessionConfiguration {
        let cfg = URLSessionConfiguration.ephemeral
        cfg.timeoutIntervalForRequest = requestTimeout
        cfg.timeoutIntervalForResource = resourceTimeout
        cfg.waitsForConnectivity = false
        cfg.urlCache = nil
        cfg.requestCachePolicy = .reloadIgnoringLocalCacheData
        cfg.httpCookieStorage = nil
        cfg.httpShouldSetCookies = false
        return cfg
    }

    public func fetchHealth(host: FleetHostConfig, token: String = "") async throws -> HealthResponse {
        try await get(path: "/v1/health", host: host, token: token)
    }

    public func fetchSnapshot(host: FleetHostConfig, token: String = "") async throws -> HostSnapshot {
        try await get(path: "/v1/snapshot", host: host, token: token)
    }

    enum Detail: String { case usage, network, closed }

    /// HEAD renews (or releases) a single viewer without downloading another copy
    /// of the full snapshot just received on the stream.
    func requestDetails(
        host: FleetHostConfig, token: String, detail: Detail,
        viewer: UUID, sequence: UInt64, needsBody: Bool
    ) async throws -> HostSnapshot? {
        let path = "/v1/snapshot?detail=\(detail.rawValue)&viewer=\(viewer.uuidString)&seq=\(sequence)"
        if needsBody { return try await get(path: path, host: host, token: token) }
        var request = URLRequest(url: try validatedURL(path: path, host: host))
        request.httpMethod = "HEAD"
        applyClientHeaders(to: &request, token: token)
        let (_, response) = try await session.data(for: request)
        try Self.validateHTTP(response)
        return nil
    }

    public func fetchHistory(
        host: FleetHostConfig,
        token: String = "",
        window: HistoryWindow
    ) async throws -> HistoryResponse {
        let w = window == .live ? "15m" : window.rawValue
        return try await get(path: "/v1/history?window=\(w)", host: host, token: token)
    }

    public func fetchEvents(
        host: FleetHostConfig,
        token: String = "",
        limit: Int = 60
    ) async throws -> [FleetEvent] {
        try await fetchEventPage(host: host, token: token, limit: limit).events
    }

    func fetchEventPage(host: FleetHostConfig, token: String, limit: Int) async throws -> EventsResponse {
        try await get(path: "/v1/events?limit=\(limit)", host: host, token: token)
    }

    public func fetchAlertConfig(host: FleetHostConfig, token: String = "") async throws -> AlertConfig {
        try await get(path: "/v1/alerts/config", host: host, token: token)
    }

    public func updateAlertConfig(
        host: FleetHostConfig,
        token: String = "",
        config: AlertConfig
    ) async throws -> AlertConfig {
        let url = try validatedURL(path: "/v1/alerts/config", host: host)
        var req = URLRequest(url: url)
        req.httpMethod = "PUT"
        applyClientHeaders(to: &req, token: token)
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try FleetJSON.makeEncoder().encode(config)

        let (data, response) = try await session.data(for: req)
        try Self.validateHTTP(response)
        return try FleetJSON.makeDecoder().decode(AlertConfig.self, from: data)
    }

    /// Streams a full snapshot first and mostly summaries after that. Older agents ignore `detail`
    /// and always send full snapshots.
    public func stream(host: FleetHostConfig, token: String = "") -> AsyncThrowingStream<StreamMessage, Error> {
        AsyncThrowingStream(bufferingPolicy: .bufferingOldest(64)) { continuation in
            do {
                let url = try validatedURL(path: "/v1/stream?detail=summary", host: host)
                var req = URLRequest(url: url)
                applyClientHeaders(to: &req, token: token)
                req.setValue("text/event-stream", forHTTPHeaderField: "Accept")
                req.cachePolicy = .reloadIgnoringLocalCacheData
                let task = streamSession.dataTask(with: req)
                task.delegate = StreamReceiver(continuation)
                continuation.onTermination = { [weak task] _ in task?.cancel() }
                task.resume()
            } catch {
                continuation.finish(throwing: error)
            }
        }
    }

    private func get<T: Decodable>(path: String, host: FleetHostConfig, token: String) async throws -> T {
        let url = try validatedURL(path: path, host: host)
        var req = URLRequest(url: url)
        applyClientHeaders(to: &req, token: token)
        let (data, response) = try await session.data(for: req)
        try Self.validateHTTP(response)
        return try FleetJSON.makeDecoder().decode(T.self, from: data)
    }

    private func applyClientHeaders(to req: inout URLRequest, token: String) {
        req.setValue("1", forHTTPHeaderField: "X-FleetStats")
        let trimmed = token.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty {
            req.setValue("Bearer \(trimmed)", forHTTPHeaderField: "Authorization")
        }
    }

    /// Ensures bearer tokens are never sent over plaintext HTTP to public internet hosts.
    /// Plaintext HTTP is permitted only for loopback, Tailscale CGNAT/ULA, `.ts.net`,
    /// or single-label MagicDNS names; all other hosts must use `https://`.
    public static func isAllowedPlaintextHost(_ rawHost: String) -> Bool {
        let host = rawHost.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        if host == "localhost" || host == "127.0.0.1" || host == "::1" {
            return true
        }
        if host.hasSuffix(".ts.net") || host.hasSuffix(".tailscale.net") {
            return true
        }
        // Tailscale IPv4 CGNAT (100.64.0.0/10)
        let octets = host.split(separator: ".").compactMap { UInt8($0) }
        if octets.count == 4 {
            return octets[0] == 100 && (64...127).contains(octets[1])
        }
        // Tailscale IPv6 ULA (fd7a:115c:a1e0::/48)
        if host.hasPrefix("fd7a:115c:a1e0:") {
            return true
        }
        // Single-label MagicDNS hostname (e.g. "linux-tower", "mac-mini")
        if !host.contains(".") && !host.contains(":") && !host.isEmpty {
            return true
        }
        return false
    }

    private func validatedURL(path: String, host: FleetHostConfig) throws -> URL {
        guard let base = host.baseURL,
              let url = URL(string: path, relativeTo: base)?.absoluteURL,
              let hostName = url.host else {
            throw FleetClientError.invalidURL
        }
        if url.scheme == "http" && !Self.isAllowedPlaintextHost(hostName) {
            throw FleetClientError.insecureRemoteHost(hostName)
        }
        return url
    }

    fileprivate static func validateHTTP(_ response: URLResponse) throws {
        guard let http = response as? HTTPURLResponse else {
            throw FleetClientError.network("Non-HTTP response")
        }
        if http.statusCode == 401 {
            throw FleetClientError.unauthorized
        }
        guard (200..<300).contains(http.statusCode) else {
            throw FleetClientError.httpStatus(http.statusCode)
        }
    }
}

/// A single delegate per stream. URLSession serializes callbacks on its default
/// delegate queue. Cancellation touches only the URLSessionTask.
private final class StreamReceiver: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let continuation: AsyncThrowingStream<StreamMessage, Error>.Continuation
    private var parser = StreamParser()

    init(_ continuation: AsyncThrowingStream<StreamMessage, Error>.Continuation) {
        self.continuation = continuation
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping @Sendable (URLSession.ResponseDisposition) -> Void) {
        do {
            try FleetClient.validateHTTP(response)
            completionHandler(.allow)
        } catch {
            continuation.finish(throwing: error)
            completionHandler(.cancel)
        }
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        do {
            try parser.receive(data) { [continuation] message in
                if case .dropped = continuation.yield(message) {
                    // Reconnect and catch up events instead of creating a silent gap.
                    throw FleetClientError.network("Fell behind the telemetry stream.")
                }
            }
        } catch {
            continuation.finish(throwing: error)
            dataTask.cancel()
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        continuation.finish(throwing: error)
    }
}

/// fleetd emits one JSON value per data line. Process URLSession chunks as
/// bytes, retaining only an unfinished line across callbacks.
struct StreamParser {
    private let decoder = FleetJSON.makeDecoder()
    private var partial = Data()
    static let maxLineBytes = 2 * 1024 * 1024

    mutating func receive(_ data: Data, emit: (StreamMessage) throws -> Void) throws {
        var rest = data[...]
        while !rest.isEmpty {
            let end = rest.firstIndex(of: 10) ?? rest.endIndex
            let bytes = rest[..<end]
            guard bytes.count <= Self.maxLineBytes - partial.count else {
                throw FleetClientError.network("Telemetry line too large.")
            }
            if end == rest.endIndex {
                partial.append(bytes)
                return
            }
            if partial.isEmpty {
                try decode(bytes, emit: emit)
            } else {
                partial.append(bytes)
                try decode(partial, emit: emit)
                partial.removeAll(keepingCapacity: false)
            }
            rest = rest[(end + 1)...]
        }
    }

    private func decode(_ line: Data, emit: (StreamMessage) throws -> Void) throws {
        guard line.starts(with: "data:".utf8),
              let message = try? decoder.decode(StreamMessage.self, from: line.dropFirst(5)) else { return }
        try emit(message)
    }
}
