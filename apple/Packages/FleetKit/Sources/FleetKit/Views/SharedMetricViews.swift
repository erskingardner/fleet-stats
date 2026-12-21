import SwiftUI

/// Lightweight Fritsch-Carlson monotone cubic spline builder for SwiftUI `Canvas` charts.
/// Matches Swift Charts' `.interpolationMethod(.monotone)` without overshooting `[0, maxY]`
/// while avoiding Swift Charts' ~45x per-frame layout overhead and framework memory footprint.
enum ChartCurve {
    static func clampedUInt64(_ value: Double) -> UInt64 {
        guard value.isFinite, value > 0 else { return 0 }
        let maxSafe = Double(UInt64.max).nextDown
        return UInt64(min(value, maxSafe))
    }

    static func plotPoints(
        from points: [HistoryPoint],
        maxY: Double,
        plotRect: CGRect,
        value: (HistoryPoint) -> Double
    ) -> [CGPoint] {
        guard points.count >= 2 else { return [] }
        let safeMax = max(maxY, 1e-9)
        let firstTs = Double(points.first!.timestamp)
        let lastTs = Double(points.last!.timestamp)
        let tsSpan = lastTs - firstTs

        var coords: [CGPoint] = []
        coords.reserveCapacity(points.count)
        for (i, pt) in points.enumerated() {
            let xFrac: CGFloat = tsSpan > 0
                ? CGFloat((Double(pt.timestamp) - firstTs) / tsSpan)
                : CGFloat(i) / CGFloat(points.count - 1)
            let rawVal = value(pt)
            let clampedVal = rawVal.isFinite ? min(max(rawVal, 0), safeMax) : 0
            let yFrac = CGFloat(clampedVal / safeMax)
            let x = plotRect.minX + plotRect.width * xFrac
            let y = plotRect.maxY - plotRect.height * yFrac
            coords.append(CGPoint(x: x, y: y))
        }
        return coords
    }

    static func monotonePath(through pts: [CGPoint]) -> Path {
        var path = Path()
        guard pts.count >= 2 else { return path }
        path.move(to: pts[0])
        let n = pts.count
        if n == 2 {
            path.addLine(to: pts[1])
            return path
        }

        // Compute segment slopes and Fritsch-Carlson monotone tangents.
        var dx = [CGFloat](repeating: 0, count: n - 1)
        var slopes = [CGFloat](repeating: 0, count: n - 1)
        for i in 0..<(n - 1) {
            let d = pts[i + 1].x - pts[i].x
            dx[i] = d
            slopes[i] = d > 1e-6 ? (pts[i + 1].y - pts[i].y) / d : 0
        }

        var tangents = [CGFloat](repeating: 0, count: n)
        tangents[0] = slopes[0]
        tangents[n - 1] = slopes[n - 2]
        for i in 1..<(n - 1) {
            if slopes[i - 1] * slopes[i] <= 0 {
                tangents[i] = 0
            } else {
                tangents[i] = (slopes[i - 1] + slopes[i]) * 0.5
            }
        }

        for i in 0..<(n - 1) {
            let m = slopes[i]
            if abs(m) < 1e-9 {
                tangents[i] = 0
                tangents[i + 1] = 0
                continue
            }
            let alpha = tangents[i] / m
            let beta = tangents[i + 1] / m
            let h = hypot(alpha, beta)
            if h > 3.0 {
                let scale = 3.0 / h
                tangents[i] = scale * alpha * m
                tangents[i + 1] = scale * beta * m
            }
        }

        for i in 0..<(n - 1) {
            let p0 = pts[i]
            let p1 = pts[i + 1]
            let step = dx[i] / 3.0
            if step <= 1e-6 {
                path.addLine(to: p1)
            } else {
                let c1 = CGPoint(x: p0.x + step, y: p0.y + tangents[i] * step)
                let c2 = CGPoint(x: p1.x - step, y: p1.y - tangents[i + 1] * step)
                path.addCurve(to: p1, control1: c1, control2: c2)
            }
        }
        return path
    }

    static func closedAreaPath(from line: Path, pts: [CGPoint], baselineY: CGFloat) -> Path {
        var area = line
        area.addLine(to: CGPoint(x: pts[pts.count - 1].x, y: baselineY))
        area.addLine(to: CGPoint(x: pts[0].x, y: baselineY))
        area.closeSubpath()
        return area
    }

    static func drawGrid(in ctx: inout GraphicsContext, plotRect: CGRect) {
        let gridColor = Color.secondary.opacity(0.22)
        let style = StrokeStyle(lineWidth: 0.5, dash: [2, 2])
        for frac in [CGFloat(0.0), CGFloat(0.5), CGFloat(1.0)] {
            let y = plotRect.minY + plotRect.height * frac
            var line = Path()
            line.move(to: CGPoint(x: plotRect.minX, y: y))
            line.addLine(to: CGPoint(x: plotRect.maxX, y: y))
            ctx.stroke(line, with: .color(gridColor), style: style)
        }
    }

    static func timeAxisDescriptor(for points: [HistoryPoint]) -> AXNumericDataAxisDescriptor {
        let firstSec = Double(points.first?.timestamp ?? 0) / 1000.0
        let lastSec = Double(points.last?.timestamp ?? 0) / 1000.0
        let span = max(0, lastSec - firstSec)
        let upper = lastSec > firstSec ? lastSec : firstSec + 1.0
        return AXNumericDataAxisDescriptor(
            title: "Time",
            range: firstSec...upper,
            gridlinePositions: []
        ) { sec in
            let date = Date(timeIntervalSince1970: sec)
            if span < 3600 {
                return date.formatted(date: .omitted, time: .standard)
            } else if span >= 43_200 {
                return date.formatted(date: .abbreviated, time: .shortened)
            } else {
                return date.formatted(date: .omitted, time: .shortened)
            }
        }
    }
}

public struct MetricSparkline: View, AXChartDescriptorRepresentable {
    public let points: [HistoryPoint]
    public let valueKeyPath: KeyPath<HistoryPoint, Double> & Sendable
    public let tint: Color
    public var maxY: Double = 100
    public let title: String

    public init(
        points: [HistoryPoint],
        value: KeyPath<HistoryPoint, Double> & Sendable,
        tint: Color,
        maxY: Double = 100,
        title: String = "Utilization History"
    ) {
        self.points = points
        self.valueKeyPath = value
        self.tint = tint
        self.maxY = maxY
        self.title = title
    }

    nonisolated public func makeChartDescriptor() -> AXChartDescriptor {
        let safeMax = max(maxY, 1)
        let xAxis = ChartCurve.timeAxisDescriptor(for: points)
        let yAxis = AXNumericDataAxisDescriptor(
            title: "Percentage",
            range: 0...safeMax,
            gridlinePositions: [0, safeMax / 2, safeMax]
        ) { val in
            ByteFormatters.percent(val)
        }
        let dataPoints = points.map { pt in
            let v = pt[keyPath: valueKeyPath]
            return AXDataPoint(
                x: Double(pt.timestamp) / 1000.0,
                y: v.isFinite ? v : 0
            )
        }
        let series = AXDataSeriesDescriptor(
            name: title,
            isContinuous: true,
            dataPoints: dataPoints
        )
        let latest = points.last.map { ByteFormatters.percent($0[keyPath: valueKeyPath]) } ?? "No data"
        return AXChartDescriptor(
            title: title,
            summary: "Latest value \(latest) across \(points.count) samples",
            xAxis: xAxis,
            yAxis: yAxis,
            additionalAxes: [],
            series: [series]
        )
    }

    public var body: some View {
        HStack(spacing: 5) {
            Canvas { ctx, size in
                let plotRect = CGRect(x: 0, y: 5, width: size.width, height: max(1, size.height - 10))
                ChartCurve.drawGrid(in: &ctx, plotRect: plotRect)

                let pts = ChartCurve.plotPoints(from: points, maxY: maxY, plotRect: plotRect) {
                    $0[keyPath: valueKeyPath]
                }
                guard pts.count >= 2 else { return }

                let line = ChartCurve.monotonePath(through: pts)
                let area = ChartCurve.closedAreaPath(from: line, pts: pts, baselineY: plotRect.maxY)
                ctx.fill(
                    area,
                    with: .linearGradient(
                        Gradient(colors: [tint.opacity(0.32), tint.opacity(0.03)]),
                        startPoint: CGPoint(x: 0, y: plotRect.minY),
                        endPoint: CGPoint(x: 0, y: plotRect.maxY)
                    )
                )
                ctx.stroke(
                    line,
                    with: .color(tint),
                    style: StrokeStyle(lineWidth: 1.75, lineCap: .round, lineJoin: .round)
                )
            }

            VStack(alignment: .leading, spacing: 0) {
                Text("\(Int(maxY))%")
                Spacer(minLength: 0)
                Text("\(Int(maxY / 2))%")
                Spacer(minLength: 0)
                Text("0%")
            }
            .font(.system(size: 9, design: .monospaced))
            .foregroundStyle(.secondary)
            .frame(width: 28, alignment: .leading)
        }
        .frame(height: 68)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(title)
        .accessibilityChartDescriptor(self)
    }
}

public struct DualThroughputChart: View, AXChartDescriptorRepresentable {
    public let points: [HistoryPoint]
    public let primaryValue: KeyPath<HistoryPoint, UInt64> & Sendable
    public let secondaryValue: KeyPath<HistoryPoint, UInt64> & Sendable
    public let primaryColor: Color
    public let secondaryColor: Color
    public let title: String
    public let primaryLabel: String
    public let secondaryLabel: String

    public init(
        points: [HistoryPoint],
        primary: KeyPath<HistoryPoint, UInt64> & Sendable,
        secondary: KeyPath<HistoryPoint, UInt64> & Sendable,
        primaryColor: Color,
        secondaryColor: Color,
        title: String = "Throughput History",
        primaryLabel: String = "Primary",
        secondaryLabel: String = "Secondary"
    ) {
        self.points = points
        self.primaryValue = primary
        self.secondaryValue = secondary
        self.primaryColor = primaryColor
        self.secondaryColor = secondaryColor
        self.title = title
        self.primaryLabel = primaryLabel
        self.secondaryLabel = secondaryLabel
    }

    nonisolated private var maxRate: Double {
        let maxVal = points.reduce(UInt64(1024)) { acc, pt in
            max(acc, max(pt[keyPath: primaryValue], pt[keyPath: secondaryValue]))
        }
        return Double(maxVal) * 1.15
    }

    nonisolated public func makeChartDescriptor() -> AXChartDescriptor {
        let ceiling = maxRate
        let xAxis = ChartCurve.timeAxisDescriptor(for: points)
        let yAxis = AXNumericDataAxisDescriptor(
            title: "Throughput",
            range: 0...ceiling,
            gridlinePositions: [0, ceiling / 2, ceiling]
        ) { val in
            ByteFormatters.compactMenuRate(ChartCurve.clampedUInt64(val))
        }
        let primarySeries = AXDataSeriesDescriptor(
            name: primaryLabel,
            isContinuous: true,
            dataPoints: points.map {
                AXDataPoint(x: Double($0.timestamp) / 1000.0, y: Double($0[keyPath: primaryValue]))
            }
        )
        let secondarySeries = AXDataSeriesDescriptor(
            name: secondaryLabel,
            isContinuous: true,
            dataPoints: points.map {
                AXDataPoint(x: Double($0.timestamp) / 1000.0, y: Double($0[keyPath: secondaryValue]))
            }
        )
        let latestPrimary = ByteFormatters.compactMenuRate(points.last?[keyPath: primaryValue] ?? 0)
        let latestSecondary = ByteFormatters.compactMenuRate(points.last?[keyPath: secondaryValue] ?? 0)
        return AXChartDescriptor(
            title: title,
            summary: "Latest \(primaryLabel) \(latestPrimary), \(secondaryLabel) \(latestSecondary) across \(points.count) samples",
            xAxis: xAxis,
            yAxis: yAxis,
            additionalAxes: [],
            series: [secondarySeries, primarySeries]
        )
    }

    public var body: some View {
        let ceiling = maxRate
        HStack(spacing: 5) {
            Canvas { ctx, size in
                let plotRect = CGRect(x: 0, y: 5, width: size.width, height: max(1, size.height - 10))
                ChartCurve.drawGrid(in: &ctx, plotRect: plotRect)

                let secondaryPts = ChartCurve.plotPoints(from: points, maxY: ceiling, plotRect: plotRect) {
                    Double($0[keyPath: secondaryValue])
                }
                let primaryPts = ChartCurve.plotPoints(from: points, maxY: ceiling, plotRect: plotRect) {
                    Double($0[keyPath: primaryValue])
                }

                if secondaryPts.count >= 2 {
                    let secondaryLine = ChartCurve.monotonePath(through: secondaryPts)
                    let secondaryArea = ChartCurve.closedAreaPath(
                        from: secondaryLine,
                        pts: secondaryPts,
                        baselineY: plotRect.maxY
                    )
                    ctx.fill(secondaryArea, with: .color(secondaryColor.opacity(0.18)))
                    ctx.stroke(
                        secondaryLine,
                        with: .color(secondaryColor),
                        style: StrokeStyle(lineWidth: 1.5, lineCap: .round, lineJoin: .round)
                    )
                }

                if primaryPts.count >= 2 {
                    let primaryLine = ChartCurve.monotonePath(through: primaryPts)
                    ctx.stroke(
                        primaryLine,
                        with: .color(primaryColor),
                        style: StrokeStyle(lineWidth: 1.5, lineCap: .round, lineJoin: .round)
                    )
                }
            }

            VStack(alignment: .leading, spacing: 0) {
                Text(ByteFormatters.compactMenuRate(ChartCurve.clampedUInt64(ceiling)))
                Spacer(minLength: 0)
                Text(ByteFormatters.compactMenuRate(ChartCurve.clampedUInt64(ceiling / 2)))
                Spacer(minLength: 0)
                Text("0 B/s")
            }
            .font(.system(size: 9, design: .monospaced))
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .fixedSize(horizontal: true, vertical: false)
        }
        .frame(height: 68)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(title)
        .accessibilityChartDescriptor(self)
    }
}

public struct MemoryBreakdownBar: View {
    public let memory: MemoryMetrics

    public init(memory: MemoryMetrics) {
        self.memory = memory
    }

    public var body: some View {
        let total = max(Double(memory.totalBytes), 1)
        GeometryReader { geo in
            HStack(spacing: 1) {
                segment(Double(memory.appBytes) / total, color: .blue, width: geo.size.width)
                segment(Double(memory.wiredBytes) / total, color: .orange, width: geo.size.width)
                segment(Double(memory.compressedBytes) / total, color: .purple, width: geo.size.width)
                segment(Double(memory.cachedBytes) / total, color: .teal.opacity(0.6), width: geo.size.width)
                Spacer(minLength: 0)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color.secondary.opacity(0.16))
            .clipShape(RoundedRectangle(cornerRadius: 4, style: .continuous))
        }
        .frame(height: 10)
    }

    @ViewBuilder
    private func segment(_ fraction: Double, color: Color, width: CGFloat) -> some View {
        let w = max(0, width * min(1, fraction))
        if w >= 1 {
            Rectangle()
                .fill(color)
                .frame(width: w)
        }
    }
}

public struct PressureBadge: View {
    public let level: PressureLevel
    public let pct: Double

    public init(level: PressureLevel, pct: Double) {
        self.level = level
        self.pct = pct
    }

    private var color: Color {
        switch level {
        case .normal: .green
        case .warn: .orange
        case .critical: .red
        }
    }

    private var label: String {
        switch level {
        case .normal: "Normal"
        case .warn: "Warning"
        case .critical: "Critical"
        }
    }

    public var body: some View {
        HStack(spacing: 4) {
            Circle()
                .fill(color)
                .frame(width: 6, height: 6)
            Text("Pressure: \(label) (\(Int(pct.rounded()))%)")
                .font(.system(size: 10.5, weight: .medium))
                .foregroundStyle(level == .normal ? .secondary : color)
        }
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(color.opacity(0.12), in: Capsule())
    }
}

public struct CoreUsageGrid: View {
    public let cores: [CoreUsage]
    private static let barHeight: CGFloat = 26

    public init(cores: [CoreUsage]) {
        self.cores = cores
    }

    public var body: some View {
        let columns = Array(
            repeating: GridItem(.flexible(), spacing: 4),
            count: cores.count > 12 ? 8 : min(max(cores.count, 1), 8)
        )
        LazyVGrid(columns: columns, spacing: 5) {
            ForEach(cores) { core in
                VStack(spacing: 2) {
                    ZStack(alignment: .bottom) {
                        RoundedRectangle(cornerRadius: 2.5)
                            .fill(Color.secondary.opacity(0.15))
                        RoundedRectangle(cornerRadius: 2.5)
                            .fill(coreColor(core))
                            .frame(height: max(2, Self.barHeight * min(1, max(0, core.usagePct) / 100.0)))
                    }
                    .frame(height: Self.barHeight)

                    Text(coreLabel(core))
                        .font(.system(size: 8.5, weight: .medium, design: .monospaced))
                        .foregroundStyle(.secondary)
                }
            }
        }
    }

    private func coreLabel(_ core: CoreUsage) -> String {
        switch core.kind {
        case .performance: "P\(core.index + 1)"
        case .efficiency: "E\(core.index + 1)"
        case .standard: "C\(core.index + 1)"
        }
    }

    private func coreColor(_ core: CoreUsage) -> Color {
        if core.usagePct >= 90 { return .red }
        if core.usagePct >= 70 { return .orange }
        switch core.kind {
        case .performance: return .blue
        case .efficiency: return .cyan
        case .standard: return .blue
        }
    }
}
