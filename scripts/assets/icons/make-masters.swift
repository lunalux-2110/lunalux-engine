// Flattens the Icon Composer artwork into the 1024x1024 master PNGs that
// scripts/lib-build.sh's lunalux_build_icns expects. Icon Composer's .icon
// bundle is an Xcode input; this project builds with shell scripts, so the
// composition it describes (icon.json: a vertical gradient behind the
// artwork at 0.44 scale) is reproduced here instead.
import AppKit
import CoreGraphics
import Foundation

let args = CommandLine.arguments
guard args.count == 7 else {
    FileHandle.standardError.write("usage: mkicon <art.png> <out.png> <r> <g> <b> <scale>\n".data(using: .utf8)!)
    exit(2)
}
let artPath = args[1], outPath = args[2]
let baseR = Double(args[3])!, baseG = Double(args[4])!, baseB = Double(args[5])!
let artScale = CGFloat(Double(args[6])!)

let size: CGFloat = 1024
// Apple's macOS icon grid: the rounded square sits inset inside the canvas
// rather than filling it, so the icon lines up with every other app in the
// Dock instead of looking oversized.
let inset: CGFloat = 100
let radius: CGFloat = 185

guard let art = NSImage(contentsOfFile: artPath) else {
    FileHandle.standardError.write("cannot read \(artPath)\n".data(using: .utf8)!)
    exit(1)
}

let cs = CGColorSpace(name: CGColorSpace.displayP3)!
guard let ctx = CGContext(data: nil, width: Int(size), height: Int(size),
                          bitsPerComponent: 8, bytesPerRow: 0,
                          space: cs,
                          bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else {
    FileHandle.standardError.write("cannot create context\n".data(using: .utf8)!)
    exit(1)
}

let square = CGRect(x: inset, y: inset, width: size - inset * 2, height: size - inset * 2)
let shape = CGPath(roundedRect: square, cornerWidth: radius, cornerHeight: radius, transform: nil)

// Background: the icon.json fill, lifted at the top the way Icon Composer's
// "automatic-gradient" does, so the tile has some depth rather than reading
// as a flat black square.
ctx.saveGState()
ctx.addPath(shape)
ctx.clip()
let lift: Double = 0.16
let top = CGColor(colorSpace: cs, components: [CGFloat(baseR + lift), CGFloat(baseG + lift * 0.9),
                                               CGFloat(baseB + lift * 1.3), 1.0])!
let bottom = CGColor(colorSpace: cs, components: [CGFloat(baseR), CGFloat(baseG), CGFloat(baseB), 1.0])!
let gradient = CGGradient(colorsSpace: cs, colors: [top, bottom] as CFArray, locations: [0.0, 0.7])!
ctx.drawLinearGradient(gradient,
                       start: CGPoint(x: size / 2, y: size),
                       end: CGPoint(x: size / 2, y: size * 0.3),
                       options: [.drawsBeforeStartLocation, .drawsAfterEndLocation])
ctx.restoreGState()

// The artwork, centred at the scale icon.json asks for, with the soft drop
// shadow its `shadow: neutral` layer describes.
var rect = CGRect(x: 0, y: 0, width: size, height: size)
guard let cgArt = art.cgImage(forProposedRect: &rect, context: nil, hints: nil) else {
    FileHandle.standardError.write("cannot rasterise artwork\n".data(using: .utf8)!)
    exit(1)
}
let drawn = size * artScale
let origin = (size - drawn) / 2
ctx.saveGState()
ctx.addPath(shape)
ctx.clip()
ctx.setShadow(offset: CGSize(width: 0, height: -drawn * 0.02), blur: drawn * 0.06,
              color: CGColor(colorSpace: cs, components: [0, 0, 0, 0.5])!)
ctx.draw(cgArt, in: CGRect(x: origin, y: origin, width: drawn, height: drawn))
ctx.restoreGState()

guard let image = ctx.makeImage() else { exit(1) }
let url = URL(fileURLWithPath: outPath) as CFURL
guard let dest = CGImageDestinationCreateWithURL(url, "public.png" as CFString, 1, nil) else { exit(1) }
CGImageDestinationAddImage(dest, image, nil)
guard CGImageDestinationFinalize(dest) else { exit(1) }
print("wrote \(outPath)")
