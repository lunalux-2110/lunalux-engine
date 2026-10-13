// The Sender app's placeholder artwork (R-41): what it sends — seven 75 %
// colour bars over the castellations and the PLUGE row, on a transparent
// canvas — for make-masters.swift to put on the family's tile. The owner
// is designing the real one; when it comes, it replaces sender.png and this
// file has done its job.
//
//   swiftc -O scripts/assets/icons/make-bars-art.swift -o /tmp/mkbars
//   /tmp/mkbars /tmp/bars-art.png
import AppKit
import CoreGraphics
import Foundation

let args = CommandLine.arguments
guard args.count == 2 else {
    FileHandle.standardError.write("usage: mkbars <out.png>\n".data(using: .utf8)!)
    exit(2)
}

let width: CGFloat = 1024, height: CGFloat = 768
let cs = CGColorSpace(name: CGColorSpace.displayP3)!
guard let ctx = CGContext(data: nil, width: Int(width), height: Int(height),
                          bitsPerComponent: 8, bytesPerRow: 0, space: cs,
                          bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else {
    exit(1)
}

func color(_ r: CGFloat, _ g: CGFloat, _ b: CGFloat) -> CGColor {
    CGColor(colorSpace: cs, components: [r, g, b, 1.0])!
}

// A rounded screen, so the bars read as a picture rather than a flag.
let screen = CGRect(x: 0, y: 0, width: width, height: height)
ctx.addPath(CGPath(roundedRect: screen, cornerWidth: 64, cornerHeight: 64, transform: nil))
ctx.clip()

let bars: [CGColor] = [
    color(0.75, 0.75, 0.75), color(0.75, 0.75, 0.0), color(0.0, 0.75, 0.75),
    color(0.0, 0.75, 0.0), color(0.75, 0.0, 0.75), color(0.75, 0.0, 0.0),
    color(0.0, 0.0, 0.75),
]
let castellations: [CGColor] = [
    color(0.0, 0.0, 0.75), color(0.07, 0.07, 0.07), color(0.75, 0.0, 0.75),
    color(0.07, 0.07, 0.07), color(0.0, 0.75, 0.75), color(0.07, 0.07, 0.07),
    color(0.75, 0.75, 0.75),
]
let barWidth = width / CGFloat(bars.count)
// Core Graphics' origin is the bottom left: the bars are the top two thirds.
let barsBottom = height / 3
for (i, bar) in bars.enumerated() {
    ctx.setFillColor(bar)
    ctx.fill(CGRect(x: CGFloat(i) * barWidth, y: barsBottom,
                    width: barWidth + 1, height: height - barsBottom))
}
let castellationHeight = height / 12
for (i, c) in castellations.enumerated() {
    ctx.setFillColor(c)
    ctx.fill(CGRect(x: CGFloat(i) * barWidth, y: barsBottom - castellationHeight,
                    width: barWidth + 1, height: castellationHeight))
}
// The PLUGE row: -I, white, +Q, then black with its two steps.
let bottom: [(CGFloat, CGColor)] = [
    (1.25, color(0.0, 0.13, 0.30)), (1.25, color(1.0, 1.0, 1.0)),
    (1.25, color(0.20, 0.0, 0.42)), (1.25, color(0.07, 0.07, 0.07)),
    (0.33, color(0.03, 0.03, 0.03)), (0.34, color(0.07, 0.07, 0.07)),
    (0.33, color(0.11, 0.11, 0.11)), (1.0, color(0.07, 0.07, 0.07)),
]
var x: CGFloat = 0
for (share, c) in bottom {
    ctx.setFillColor(c)
    let w = share * barWidth
    ctx.fill(CGRect(x: x, y: 0, width: w + 1, height: barsBottom - castellationHeight))
    x += w
}

guard let image = ctx.makeImage() else { exit(1) }
let url = URL(fileURLWithPath: args[1]) as CFURL
guard let dest = CGImageDestinationCreateWithURL(url, "public.png" as CFString, 1, nil) else { exit(1) }
CGImageDestinationAddImage(dest, image, nil)
guard CGImageDestinationFinalize(dest) else { exit(1) }
