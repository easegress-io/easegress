import CoreGraphics
import Foundation

let owner = Int(CommandLine.arguments[1])!
let windows = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID) as? [[String: Any]] ?? []
for window in windows {
    guard
        window[kCGWindowOwnerPID as String] as? Int == owner,
        let raw = window[kCGWindowBounds as String] as? NSDictionary,
        let bounds = CGRect(dictionaryRepresentation: raw),
        bounds.width >= 200, bounds.height >= 200
    else { continue }
    print("\(Int(bounds.width))x\(Int(bounds.height))")
}
