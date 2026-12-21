import SwiftUI

/// Lightweight Fritsch-Carlson monotone cubic spline builder for SwiftUI `Canvas` charts.
/// Matches Swift Charts' `.interpolationMethod(.monotone)` without overshooting `[minY, maxY]`
/// while avoiding Swift Charts' ~45x per-frame layout overhead and framework memory footprint.
private enum ChartCurve {
    static func plotPoints(
        from points: [HistoryPoint],
        maxY: Double,
        plotRect: CGRect,
        value: (HistoryPoint) -> Double
    ) -> [CGPoint] {
        guard !points.isEmpty else { return [] }
        let safeMax = max(maxY, 1e-9)
        let firstTs = points.first!.timestamp
        let lastTs = points.last!.timestamp
        let tsSpan = Double(lastTs - firstTs)

        var coords: [CGPoint] = []
        coords.reserveCapacity(points.count)
        for (i, pt) in points.enumerated() {
            let xFrac: CGFloat
            if tsSpan > 0 {
                xFrac = CGFloat(Double(pt.timestamp - firstTs) / tsSpan)
            } else if points.count > 1 {
                xFrac = CGFloat(i) / CGFloat(points.count - 1)
            } else {
                xFrac = 1.0
            }
            let clampedVal = min(max(value(pt), 0), safeMax)
            let yFrac = CGFloat(clampedVal / safeMax)
            let x = plotRect.minX + plotRect.width * xFrac
            let y = plotRect.maxY - plotRect.height * yFrac
            coords.append(CGPoint(x: x, y: y))
        }
        return coords
    }

    static func monotonePath(through pts: [CGPoint]) -> Path {
        var path = Path()
        guard let first = pts.first else { return path }
        path.move(to: first)
        let n = pts.count
        if n == 1 {
            return path
        }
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
        guard let first = pts.first, let last = pts.last, pts.count >= 2 else { return Path() }
        var area = line
        area.addLine(to: CGPoint(x: last.x, y: baselineY))
        area.addLine(to: CGPoint(x: first.x, y: baselineY))
        area.closeSubpath()
        return area
    }

    static func drawGrid(
        in ctx: inout GraphicsContext,
        plotRect: CGRect,
        gridColor: Color = Color.secondary.opacity(0.22)
    ) {
        let style = StrokeStyle(lineWidth: 0.5, dash: [2, 2])
        for frac in [CGFloat(0.0), CGFloat(0.5), CGFloat(1.0)] {
            let y = plotRect.minY + plotRect.height * frac
            var line = Path()
            line.move(to: CGPoint(x: plotRect.minX, y: y))
            line.addLine(to: CGPoint(x: plotRect.maxX, y: y))
            ctx.stroke(line, with: .color(gridColor), style: style)
        }
    }
}

public struct MetricSparkline: View {
    public let points: [HistoryPoint]
    public let valueKeyPath: KeyPath<HistoryPoint, Double>
    public let tint: Color
    public var maxY: Double = 100

    public init(
        points: [HistoryPoint],
        value: KeyPath<HistoryPoint, Double>,
        tint: Color,
        maxY: Double = 100
    ) {
        self.points = points
        self.valueKeyPath = value
        self.tint = tint
        self.maxY = maxY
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
    }
}

public struct DualThroughputChart: View {
    public let points: [HistoryPoint]
    public let primaryValue: KeyPath<HistoryPoint, UInt64>
    public let secondaryValue: KeyPath<HistoryPoint, UInt64>
    public let primaryColor: Color
    public let secondaryColor: Color

    public init(
        points: [HistoryPoint],
        primary: KeyPath<HistoryPoint, UInt64>,
        secondary: KeyPath<HistoryPoint, UInt64>,
        primaryColor: Color,
        secondaryColor: Color
    ) {
        self.points = points
        self.primaryValue = primary
        self.secondaryValue = secondary
        self.primaryColor = primaryColor
        self.secondaryColor = secondaryColor
    }

    private var maxRate: Double {
        let maxVal = points.reduce(UInt64(1024)) { acc, pt in
            max(acc, max(pt[keyPath: primaryValue], pt[keyPath: secondaryValue]))
        }
        return Double(maxVal) * 1.15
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
                Text(ByteFormatters.compactMenuRate(UInt64(max(0, ceiling))))
                Spacer(minLength: 0)
                Text(ByteFormatters.compactMenuRate(UInt64(max(0, ceiling / 2))))
                Spacer(minLength: 0)
                Text("0 B/s")
            }
            .font(.system(size: 9, design: .monospaced))
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .fixedSize(horizontal: true, vertical: false)
        }
        .frame(height: 68)
    }
}

public struct MemoryBreakdownBar: View {
    public let memory: MemoryMetrics

    public init(memory: MemoryMetrics) {
        self.memory = memory
    }

    public var body: some View {
        let total = max(Double(memory.totalBytes), 1)
        let fractions: [(Double, Color)] = [
            (Double(memory.appBytes) / total, .blue),
            (Double(memory.wiredBytes) / total, .orange),
            (Double(memory.compressedBytes) / total, .purple),
            (Double(memory.cachedBytes) / total, .teal.opacity(0.6))
        ]
        Canvas { ctx, size in
            var x: CGFloat = 0
            for (fraction, color) in fractions {
                let w = max(0, size.width * min(1, fraction))
                guard w >= 1 else { continue }
                let clampedW = min(w, max(0, size.width - x))
                if clampedW > 0 {
                    ctx.fill(Path(CGRect(x: x, y: 0, width: clampedW, height: size.height)), with: .color(color))
                    x += clampedW + 1
                }
            }
        }
        .frame(height: 10)
        .background(Color.secondary.opacity(0.16))
        .clipShape(RoundedRectangle(cornerRadius: 4, style: .continuous))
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
