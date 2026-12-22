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
        let resp: EventsResponse = try await get(path: "/v1/events?limit=\(limit)", host: host, token: token)
        return resp.events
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
        try validateHTTP(response)
        return try FleetJSON.makeDecoder().decode(AlertConfig.self, from: data)
    }

    /// Streams a full snapshot first and mostly summaries after that. Older agents ignore `detail`
    /// and always send full snapshots.
    public func stream(host: FleetHostConfig, token: String = "") -> AsyncThrowingStream<StreamMessage, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                let url: URL
                do {
                    url = try validatedURL(path: "/v1/stream?detail=summary", host: host)
                } catch {
                    continuation.finish(throwing: error)
                    return
                }
                var req = URLRequest(url: url)
                applyClientHeaders(to: &req, token: token)
                req.setValue("text/event-stream", forHTTPHeaderField: "Accept")
                req.cachePolicy = .reloadIgnoringLocalCacheData

                do {
                    let (bytes, response) = try await streamSession.bytes(for: req)
                    try validateHTTP(response)
                    let decoder = FleetJSON.makeDecoder()

                    for try await line in bytes.lines {
                        if Task.isCancelled { break }
                        guard line.hasPrefix("data:") else { continue }
                        let payload = line.dropFirst(5).drop(while: { $0 == " " || $0 == "\t" })
                        guard !payload.isEmpty else { continue }
                        if let msg = try? decoder.decode(StreamMessage.self, from: Data(payload.utf8)) {
                            continuation.yield(msg)
                        }
                    }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in
                task.cancel()
            }
        }
    }

    private func get<T: Decodable>(path: String, host: FleetHostConfig, token: String) async throws -> T {
        let url = try validatedURL(path: path, host: host)
        var req = URLRequest(url: url)
        applyClientHeaders(to: &req, token: token)
        let (data, response) = try await session.data(for: req)
        try validateHTTP(response)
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

    private func validateHTTP(_ response: URLResponse) throws {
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
