// The Multiview icon's placeholder artwork (MV-10): four of Bench's
// television, two by two — a wall of screens — on a transparent canvas the
// size of the other artwork, ready for make-masters.swift to flatten into
// the family's tile. A stand-in until the owner draws the Multiview's own
// (the way LunaLuxViewIcon.icon is Viewer's); replace multiview.png with
// the real master and nothing else changes.
import AppKit
import CoreGraphics
import Foundation

let args = CommandLine.arguments
guard args.count == 3 else {
    FileHandle.standardError.write("usage: mkwall <tv.png> <out.png>\n".data(using: .utf8)!)
    exit(2)
}
guard let tv = NSImage(contentsOfFile: args[1]),
      let art = tv.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
    FileHandle.standardError.write("cannot read \(args[1])\n".data(using: .utf8)!)
    exit(1)
}
let size: CGFloat = 2048
let cs = CGColorSpace(name: CGColorSpace.displayP3)!
guard let ctx = CGContext(data: nil, width: Int(size), height: Int(size),
                          bitsPerComponent: 8, bytesPerRow: 0, space: cs,
                          bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else {
    exit(1)
}
// Two by two, a little gap between, the whole block the size one
// television fills in Bench's artwork.
let cell: CGFloat = size * 0.47
let gap: CGFloat = size * 0.02
let origin = (size - (cell * 2 + gap)) / 2
for row in 0..<2 {
    for column in 0..<2 {
        let rect = CGRect(x: origin + CGFloat(column) * (cell + gap),
                          y: origin + CGFloat(row) * (cell + gap),
                          width: cell, height: cell)
        ctx.draw(art, in: rect)
    }
}
guard let image = ctx.makeImage() else { exit(1) }
let rep = NSBitmapImageRep(cgImage: image)
guard let png = rep.representation(using: .png, properties: [:]) else { exit(1) }
try! png.write(to: URL(fileURLWithPath: args[2]))
