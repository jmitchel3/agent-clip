// Draws the app icon (a clipboard with a terminal prompt) as a 1024px PNG.
// Regenerate AppIcon.icns with: app/icon/build.sh
import AppKit

let size: CGFloat = 1024
let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "icon_1024.png"

func rgb(_ hex: UInt32, _ a: CGFloat = 1) -> CGColor {
    CGColor(red: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255, alpha: a)
}

func linear(_ ctx: CGContext, _ path: CGPath, _ top: CGColor, _ bottom: CGColor, _ y0: CGFloat, _ y1: CGFloat) {
    ctx.saveGState()
    ctx.addPath(path)
    ctx.clip()
    let g = CGGradient(colorsSpace: CGColorSpace(name: CGColorSpace.sRGB), colors: [top, bottom] as CFArray, locations: [0, 1])!
    ctx.drawLinearGradient(g, start: CGPoint(x: 0, y: y1), end: CGPoint(x: 0, y: y0), options: [])
    ctx.restoreGState()
}

let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(size), pixelsHigh: Int(size), bitsPerSample: 8,
                           samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
                           bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
let ctx = NSGraphicsContext.current!.cgContext

// Background tile on Apple's 1024 grid: 824px square, ~185px corner radius, soft drop shadow.
let tileRect = CGRect(x: 100, y: 100, width: 824, height: 824)
let tile = CGPath(roundedRect: tileRect, cornerWidth: 185, cornerHeight: 185, transform: nil)
ctx.saveGState()
ctx.setShadow(offset: CGSize(width: 0, height: -10), blur: 28, color: rgb(0x000000, 0.35))
ctx.addPath(tile)
ctx.setFillColor(rgb(0x1B1E26))
ctx.fillPath()
ctx.restoreGState()
linear(ctx, tile, rgb(0x343A4A), rgb(0x12141A), tileRect.minY, tileRect.maxY)

// Clipboard board.
let boardRect = CGRect(x: 287, y: 205, width: 450, height: 560)
let board = CGPath(roundedRect: boardRect, cornerWidth: 60, cornerHeight: 60, transform: nil)
ctx.saveGState()
ctx.setShadow(offset: CGSize(width: 0, height: -14), blur: 30, color: rgb(0x000000, 0.45))
ctx.addPath(board)
ctx.setFillColor(rgb(0xF4F1EA))
ctx.fillPath()
ctx.restoreGState()
linear(ctx, board, rgb(0xFBF9F4), rgb(0xE6E1D6), boardRect.minY, boardRect.maxY)

// Metal clip at the top of the board, with a hanging slot.
let clipRect = CGRect(x: 397, y: 712, width: 230, height: 108)
let clip = CGPath(roundedRect: clipRect, cornerWidth: 34, cornerHeight: 34, transform: nil)
ctx.saveGState()
ctx.setShadow(offset: CGSize(width: 0, height: -6), blur: 12, color: rgb(0x000000, 0.35))
ctx.addPath(clip)
ctx.setFillColor(rgb(0x9AA2B1))
ctx.fillPath()
ctx.restoreGState()
linear(ctx, clip, rgb(0xC9CFDA), rgb(0x7D8596), clipRect.minY, clipRect.maxY)
let slot = CGPath(roundedRect: CGRect(x: 472, y: 772, width: 80, height: 24), cornerWidth: 12, cornerHeight: 12, transform: nil)
ctx.addPath(slot)
ctx.setFillColor(rgb(0x262A35))
ctx.fillPath()

// Terminal prompt ">_" in green on the board.
ctx.setLineCap(.round)
ctx.setLineJoin(.round)
ctx.setLineWidth(50)
ctx.setStrokeColor(rgb(0x22B573))
ctx.move(to: CGPoint(x: 377, y: 572))
ctx.addLine(to: CGPoint(x: 467, y: 492))
ctx.addLine(to: CGPoint(x: 377, y: 412))
ctx.strokePath()
ctx.move(to: CGPoint(x: 517, y: 397))
ctx.addLine(to: CGPoint(x: 647, y: 397))
ctx.strokePath()

// Two faint text lines around the prompt, like queued commands.
ctx.setLineWidth(22)
ctx.setStrokeColor(rgb(0xB9B3A6))
ctx.move(to: CGPoint(x: 377, y: 660))
ctx.addLine(to: CGPoint(x: 647, y: 660))
ctx.strokePath()
ctx.move(to: CGPoint(x: 377, y: 304))
ctx.addLine(to: CGPoint(x: 560, y: 304))
ctx.strokePath()

NSGraphicsContext.current = nil
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
