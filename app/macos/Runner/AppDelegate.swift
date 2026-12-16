import Cocoa
import CoreImage
import FlutterMacOS
import ImageIO
import UniformTypeIdentifiers

@main
class AppDelegate: FlutterAppDelegate {
  var platformChannel: FlutterMethodChannel?
  var dartReady = false
  var pendingIncoming: [String] = []

  private let launchId = UUID().uuidString
  private let incomingQueue = DispatchQueue(
    label: "com.lollipopkit.unseen.incoming",
    qos: .userInitiated
  )
  private static let ciContext = CIContext()

  private static let passthroughExts: Set<String> = [
    "png", "jpg", "jpeg", "webp",
    "mp4", "mov", "m4v", "mkv", "webm", "avi", "3gp", "3g2", "mpg", "mpeg", "ts",
  ]
  private static let maxIncomingBytes: Int64 = 256 * 1024 * 1024

  override func applicationDidFinishLaunching(_ notification: Notification) {
    super.applicationDidFinishLaunching(notification)
    cleanupStaleIncomingDirs()
  }

  private var launchIncomingDir: URL {
    URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
      .appendingPathComponent("incoming", isDirectory: true)
      .appendingPathComponent(launchId, isDirectory: true)
  }

  private func cleanupStaleIncomingDirs() {
    let keep = launchId
    incomingQueue.async {
      let root = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        .appendingPathComponent("incoming", isDirectory: true)
      guard let entries = try? FileManager.default.contentsOfDirectory(
        at: root,
        includingPropertiesForKeys: nil
      ) else { return }
      for entry in entries where entry.lastPathComponent != keep {
        try? FileManager.default.removeItem(at: entry)
      }
    }
  }

  func prepareImagePath(_ path: String, completion: @escaping (String?) -> Void) {
    let launchDir = launchIncomingDir
    let url = URL(fileURLWithPath: path)
    incomingQueue.async {
      let resolved = autoreleasepool { Self.prepareIncoming(url, in: launchDir) }
      DispatchQueue.main.async { completion(resolved) }
    }
  }

  private static let clipboardImageExts: Set<String> = [
    "png", "jpg", "jpeg", "webp", "heic", "heif", "bmp", "tif", "tiff", "gif",
  ]

  /// Reads image file URLs or bitmap data from the macOS general pasteboard,
  /// doing file stat, transcoding, and disk writes off the main thread.
  func readClipboardImages(completion: @escaping ([String]) -> Void) {
    let pb = NSPasteboard.general
    let launchDir = launchIncomingDir

    // When file URLs are present (Finder Cmd+C on files or folders), stay on
    // the file path only and never fall back to Finder's TIFF icon preview.
    let allFileURLs = pb.readObjects(
      forClasses: [NSURL.self],
      options: [.urlReadingFileURLsOnly: true]
    ) as? [URL] ?? []
    if !allFileURLs.isEmpty {
      incomingQueue.async {
        let resolved = allFileURLs.compactMap { url -> String? in
          guard Self.clipboardImageExts.contains(url.pathExtension.lowercased()) else {
            return nil
          }
          return autoreleasepool { Self.prepareIncoming(url, in: launchDir) }
        }
        DispatchQueue.main.async { completion(resolved) }
      }
      return
    }

    let rawTypes: [(NSPasteboard.PasteboardType, String, Bool)] = [
      (.png, "png", true),
      (NSPasteboard.PasteboardType(UTType.jpeg.identifier), "jpg", true),
      (NSPasteboard.PasteboardType(UTType.webP.identifier), "webp", true),
      (NSPasteboard.PasteboardType(UTType.heic.identifier), "heic", false),
      (NSPasteboard.PasteboardType(UTType.heif.identifier), "heif", false),
      (.tiff, "tiff", false),
    ]
    let available = Set(pb.types ?? [])
    var payload: (Data, String, Bool)?
    for (pbType, ext, isDirect) in rawTypes where available.contains(pbType) {
      if let data = pb.data(forType: pbType), !data.isEmpty {
        payload = (data, ext, isDirect)
        break
      }
    }
    guard let (data, ext, isDirect) = payload,
          Int64(data.count) <= Self.maxIncomingBytes
    else {
      completion([])
      return
    }

    incomingQueue.async {
      let path: String? = autoreleasepool {
        if isDirect {
          return Self.writeClipboardBytes(data, ext: ext, in: launchDir)
        }
        return Self.transcodeClipboardDataToPng(data, in: launchDir)
      }
      DispatchQueue.main.async { completion(path.map { [$0] } ?? []) }
    }
  }

  /// Thread-safe conversion for non-native clipboard payloads (TIFF/HEIC)
  /// with EXIF orientation baked into upright pixels (orientation = 1).
  private static func transcodeClipboardDataToPng(_ data: Data, in dir: URL) -> String? {
    let cgImage: CGImage? = {
      if let ciImage = CIImage(data: data, options: [.applyOrientationProperty: true]) {
        let colorSpace = CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB()
        if let rendered = ciContext.createCGImage(
          ciImage,
          from: ciImage.extent,
          format: .RGBA8,
          colorSpace: colorSpace
        ) {
          return rendered
        }
      }
      guard let src = CGImageSourceCreateWithData(data as CFData, nil) else { return nil }
      return CGImageSourceCreateImageAtIndex(src, 0, nil)
    }()
    guard let cgImage else { return nil }
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let suffix = String(UUID().uuidString.prefix(8)).lowercased()
    let dst = dir.appendingPathComponent("clipboard-\(suffix).png")
    guard let dest = CGImageDestinationCreateWithURL(
      dst as CFURL,
      UTType.png.identifier as CFString,
      1,
      nil
    ) else { return nil }
    CGImageDestinationAddImage(dest, cgImage, nil)
    if CGImageDestinationFinalize(dest) {
      return dst.path
    }
    try? FileManager.default.removeItem(at: dst)
    return nil
  }

  private static func writeClipboardBytes(_ data: Data, ext: String, in dir: URL) -> String? {
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let suffix = String(UUID().uuidString.prefix(8)).lowercased()
    let dst = dir.appendingPathComponent("clipboard-\(suffix).\(ext)")
    do {
      try data.write(to: dst, options: .atomic)
      return dst.path
    } catch {
      try? FileManager.default.removeItem(at: dst)
      return nil
    }
  }

  func enqueueIncomingURLs(_ urls: [URL]) {
    let fileURLs = urls.filter(\.isFileURL)
    guard !fileURLs.isEmpty else { return }
    let launchDir = launchIncomingDir

    incomingQueue.async { [weak self] in
      let resolved = fileURLs.compactMap { url in
        autoreleasepool { Self.prepareIncoming(url, in: launchDir) }
      }
      guard !resolved.isEmpty else { return }
      DispatchQueue.main.async { [weak self] in
        guard let self else { return }
        if self.dartReady, let ch = self.platformChannel {
          ch.invokeMethod("onIncomingFiles", arguments: resolved)
        } else {
          self.pendingIncoming.append(contentsOf: resolved)
        }
      }
    }
  }

  private static func canUseFastJpegPath(_ cgImage: CGImage) -> Bool {
    guard cgImage.bitsPerComponent == 8 else { return false }
    guard let model = cgImage.colorSpace?.model, model == .rgb || model == .monochrome else {
      return false
    }
    switch cgImage.alphaInfo {
    case .none, .noneSkipFirst, .noneSkipLast:
      return true
    default:
      return false
    }
  }

  /// Extracts EXIF orientation (1..=8) and trimmed non-empty camera Make/Model only
  /// (never GPS or personal metadata) from ImageIO properties.
  private static func extractOrientationAndCameraTiff(
    from props: NSDictionary?
  ) -> (Int, [CFString: Any]) {
    let tiff = props?[kCGImagePropertyTIFFDictionary] as? NSDictionary
    let rawOrient = (props?[kCGImagePropertyOrientation] as? NSNumber)?.intValue
      ?? (tiff?[kCGImagePropertyTIFFOrientation] as? NSNumber)?.intValue
    let orientation = rawOrient.flatMap { (1...8).contains($0) ? $0 : nil } ?? 1

    var cameraTiff: [CFString: Any] = [:]
    if let make = (tiff?[kCGImagePropertyTIFFMake] as? String)?
      .trimmingCharacters(in: .whitespacesAndNewlines),
      !make.isEmpty
    {
      cameraTiff[kCGImagePropertyTIFFMake] = make
    }
    if let model = (tiff?[kCGImagePropertyTIFFModel] as? String)?
      .trimmingCharacters(in: .whitespacesAndNewlines),
      !model.isEmpty
    {
      cameraTiff[kCGImagePropertyTIFFModel] = model
    }
    return (orientation, cameraTiff)
  }

  private static func writeJpeg(
    _ cgImage: CGImage,
    to dst: URL,
    orientation: Int,
    cameraTiff: [CFString: Any]
  ) -> Bool {
    guard let dest = CGImageDestinationCreateWithURL(
      dst as CFURL,
      UTType.jpeg.identifier as CFString,
      1,
      nil
    ) else { return false }
    var destProps: [CFString: Any] = [
      kCGImageDestinationLossyCompressionQuality: 0.95,
      kCGImageDestinationOptimizeColorForSharing: true,
      kCGImagePropertyOrientation: orientation,
    ]
    if !cameraTiff.isEmpty {
      var tiffOut = cameraTiff
      tiffOut[kCGImagePropertyTIFFOrientation] = orientation
      destProps[kCGImagePropertyTIFFDictionary] = tiffOut
    }
    CGImageDestinationAddImage(dest, cgImage, destProps as CFDictionary)
    if CGImageDestinationFinalize(dest) {
      return true
    }
    try? FileManager.default.removeItem(at: dst)
    return false
  }

  private static func prepareIncoming(_ url: URL, in dir: URL) -> String? {
    guard
      let values = try? url.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey]),
      values.isRegularFile == true
    else { return nil }
    let ext = url.pathExtension.lowercased()
    if passthroughExts.contains(ext) {
      return url.path
    }
    if let size = values.fileSize, Int64(size) > maxIncomingBytes {
      return nil
    }
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let stem = sanitizeStem(url.deletingPathExtension().lastPathComponent)
    let suffix = String(UUID().uuidString.prefix(8)).lowercased()
    let dst = dir.appendingPathComponent("\(stem)-\(suffix).jpg")

    // Fast path for opaque 8-bit RGB/mono images (HEIC camera photos, etc.):
    // direct ImageIO transcode to sRGB preserving Orientation + Make/Model only (zero GPS).
    var cameraTiff: [CFString: Any] = [:]
    if let src = CGImageSourceCreateWithURL(url as CFURL, nil) {
      let props = CGImageSourceCopyPropertiesAtIndex(src, 0, nil) as NSDictionary?
      let (orientation, extractedTiff) = extractOrientationAndCameraTiff(from: props)
      cameraTiff = extractedTiff
      if let cgImage = CGImageSourceCreateImageAtIndex(src, 0, nil),
         canUseFastJpegPath(cgImage),
         writeJpeg(cgImage, to: dst, orientation: orientation, cameraTiff: cameraTiff)
      {
        return dst.path
      }
    }

    // Fallback for transparent images (PNG/GIF/TIFF), HDR, or non-RGB formats:
    // composite over white via CoreImage into 8-bit sRGB upright pixels.
    guard let ciImage = CIImage(contentsOf: url, options: [.applyOrientationProperty: true]) else {
      return nil
    }
    let white = CIImage(color: .white).cropped(to: ciImage.extent)
    let composited = ciImage.composited(over: white).settingProperties([:])
    let colorSpace = CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB()
    if let cgImage = ciContext.createCGImage(
      composited,
      from: composited.extent,
      format: .RGBA8,
      colorSpace: colorSpace
    ), writeJpeg(cgImage, to: dst, orientation: 1, cameraTiff: cameraTiff) {
      return dst.path
    }
    do {
      try ciContext.writeJPEGRepresentation(
        of: composited,
        to: dst,
        colorSpace: colorSpace,
        options: [kCGImageDestinationLossyCompressionQuality as CIImageRepresentationOption: 0.95]
      )
      return dst.path
    } catch {
      try? FileManager.default.removeItem(at: dst)
      return nil
    }
  }

  private static func sanitizeStem(_ raw: String) -> String {
    let cleaned = raw.filter { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-" || $0 == "_") }
    let trimmed = String(cleaned.prefix(40))
    return trimmed.isEmpty ? "image" : trimmed
  }

  override func application(_ application: NSApplication, open urls: [URL]) {
    let fileURLs = urls.filter(\.isFileURL)
    if !fileURLs.isEmpty {
      enqueueIncomingURLs(fileURLs)
    }
    let otherURLs = urls.filter { !$0.isFileURL }
    if !otherURLs.isEmpty {
      super.application(application, open: otherURLs)
    }
  }

  override func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
    return true
  }

  override func applicationSupportsSecureRestorableState(_ app: NSApplication) -> Bool {
    return true
  }
}
