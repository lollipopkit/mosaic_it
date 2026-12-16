import CoreTelephony
import Flutter
import ImageIO
import Photos
import PhotosUI
import UIKit
import UniformTypeIdentifiers

@main
@objc class AppDelegate: FlutterAppDelegate, FlutterImplicitEngineDelegate, PHPickerViewControllerDelegate, UIAdaptivePresentationControllerDelegate {
  private var platformChannel: FlutterMethodChannel?
  private var dartReady = false
  private var pendingIncoming: [String] = []
  private var activePickerResult: FlutterResult?
  private let launchId = UUID().uuidString
  private let incomingQueue = DispatchQueue(
    label: "com.lollipopkit.unseen.incoming",
    qos: .userInitiated
  )

  private static let nativeImageExts: Set<String> = ["png", "jpg", "jpeg", "webp"]
  private static let maxIncomingBytes: Int64 = 256 * 1024 * 1024

  override func application(
    _ application: UIApplication,
    didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?
  ) -> Bool {
    cleanupStaleIncomingDirs()
    return super.application(application, didFinishLaunchingWithOptions: launchOptions)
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

  func enqueueIncomingURLs(_ urls: [URL]) {
    let fileURLs = urls.filter(\.isFileURL)
    guard !fileURLs.isEmpty else { return }
    let scoped = fileURLs.map { ($0, $0.startAccessingSecurityScopedResource()) }
    let launchDir = launchIncomingDir

    incomingQueue.async { [weak self] in
      var copied: [String] = []
      for (url, granted) in scoped {
        defer { if granted { url.stopAccessingSecurityScopedResource() } }
        if let path = Self.copyRawToIncoming(url, in: launchDir) {
          copied.append(path)
        }
      }
      guard !copied.isEmpty else { return }
      DispatchQueue.main.async { [weak self] in
        guard let self else { return }
        if self.dartReady, let ch = self.platformChannel {
          ch.invokeMethod("onIncomingFiles", arguments: copied)
        } else {
          self.pendingIncoming.append(contentsOf: copied)
        }
      }
    }
  }

  private func presentMediaPicker(
    multiple: Bool,
    allowVideo: Bool,
    result: @escaping FlutterResult
  ) {
    guard activePickerResult == nil else {
      result([String]())
      return
    }
    guard let presenter = Self.topViewController() else {
      result([String]())
      return
    }
    // Zero-permission PHPickerViewController (no PHPhotoLibrary.shared(), no AVCaptureDevice).
    var config = PHPickerConfiguration()
    config.selectionLimit = multiple ? 0 : 1
    config.filter = allowVideo ? .any(of: [.images, .videos]) : .images
    config.preferredAssetRepresentationMode = .current
    let picker = PHPickerViewController(configuration: config)
    picker.delegate = self
    picker.presentationController?.delegate = self
    activePickerResult = result
    presenter.present(picker, animated: true)
  }

  func presentationControllerDidDismiss(_ presentationController: UIPresentationController) {
    guard let flutterResult = activePickerResult else { return }
    activePickerResult = nil
    flutterResult([String]())
  }

  func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
    picker.dismiss(animated: true)
    guard let flutterResult = activePickerResult else { return }
    activePickerResult = nil
    if results.isEmpty {
      flutterResult([String]())
      return
    }

    let launchDir = launchIncomingDir
    let group = DispatchGroup()
    let lock = NSLock()
    var resolved = Array<String?>(repeating: nil, count: results.count)

    for (index, item) in results.enumerated() {
      let provider = item.itemProvider
      // Check image before movie so composite media (e.g. Live Photos) stay images.
      let isImage = provider.hasItemConformingToTypeIdentifier(UTType.image.identifier)
      let isMovie = !isImage && provider.hasItemConformingToTypeIdentifier(UTType.movie.identifier)
      guard isImage || isMovie else { continue }
      let typeId = isImage ? UTType.image.identifier : UTType.movie.identifier
      let suggested = provider.suggestedName

      group.enter()
      provider.loadFileRepresentation(forTypeIdentifier: typeId) { [weak self] url, _ in
        defer { group.leave() }
        guard let self, let url else { return }
        // Copy the raw file into our temp dir immediately (APFS clonefile, ~1 ms)
        // while PHPicker's transient URL is valid; HEIC->JPEG transcoding happens
        // inside Flutter's detecting progress state via `prepareImage`.
        let outPath: String? = self.incomingQueue.sync {
          if isMovie {
            return Self.copyMovieToIncoming(url, suggestedStem: suggested, in: launchDir)
          }
          return Self.copyRawToIncoming(
            url,
            suggestedStem: suggested,
            in: launchDir
          )
        }
        if let outPath {
          lock.lock()
          resolved[index] = outPath
          lock.unlock()
        }
      }
    }

    group.notify(queue: .main) {
      flutterResult(resolved.compactMap { $0 })
    }
  }

  private static func topViewController() -> UIViewController? {
    let scenes = UIApplication.shared.connectedScenes
      .compactMap { $0 as? UIWindowScene }
      .filter { $0.activationState == .foregroundActive || $0.activationState == .foregroundInactive }
    guard let root = scenes.first?.windows.first(where: \.isKeyWindow)?.rootViewController
      ?? scenes.first?.windows.first?.rootViewController
    else { return nil }
    var top = root
    while let presented = top.presentedViewController {
      top = presented
    }
    return top
  }

  private static func copyMovieToIncoming(
    _ url: URL,
    suggestedStem: String?,
    in dir: URL
  ) -> String? {
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let rawExt = sanitizeExtension(url.pathExtension)
    let ext = rawExt.isEmpty ? "mov" : rawExt
    let stem = sanitizeStem(suggestedStem ?? url.deletingPathExtension().lastPathComponent)
    let dst = dir.appendingPathComponent(uniqueFileName(stem: stem, ext: ext))
    do {
      try FileManager.default.copyItem(at: url, to: dst)
      return dst.path
    } catch {
      try? FileManager.default.removeItem(at: dst)
      return nil
    }
  }

  private static func copyRawToIncoming(
    _ url: URL,
    suggestedStem: String? = nil,
    in dir: URL
  ) -> String? {
    guard
      let values = try? url.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey]),
      values.isRegularFile == true
    else { return nil }
    let ext = sanitizeExtension(url.pathExtension)
    let isMovie = !ext.isEmpty && (UTType(filenameExtension: ext)?.conforms(to: .movie) == true)
    if !isMovie, let size = values.fileSize, Int64(size) > maxIncomingBytes {
      return nil
    }
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let stem = sanitizeStem(suggestedStem ?? url.deletingPathExtension().lastPathComponent)
    let dst = dir.appendingPathComponent(uniqueFileName(stem: stem, ext: ext))
    do {
      try FileManager.default.copyItem(at: url, to: dst)
      return dst.path
    } catch {
      try? FileManager.default.removeItem(at: dst)
      return nil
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

  private static func prepareIncomingImage(_ url: URL, in dir: URL) -> String? {
    guard
      let values = try? url.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey]),
      values.isRegularFile == true
    else { return nil }
    if let size = values.fileSize, Int64(size) > maxIncomingBytes {
      return nil
    }
    let ext = sanitizeExtension(url.pathExtension)
    if nativeImageExts.contains(ext) {
      return url.path
    }
    let stem = sanitizeStem(url.deletingPathExtension().lastPathComponent)
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let dst = dir.appendingPathComponent(uniqueFileName(stem: stem, ext: "jpg"))
    let cleanupIntermediate = {
      let resolvedUrl = url.resolvingSymlinksInPath().standardizedFileURL
      let resolvedDir = dir.resolvingSymlinksInPath().standardizedFileURL
      let resolvedDst = dst.resolvingSymlinksInPath().standardizedFileURL
      if resolvedUrl.deletingLastPathComponent() == resolvedDir && resolvedDst != resolvedUrl {
        try? FileManager.default.removeItem(at: url)
      }
    }

    // Hardware ImageIO fast path for opaque 8-bit RGB/mono images (iPhone HEIC photos):
    // converts wide-gamut P3 to sRGB via OptimizeColorForSharing, avoids full-size
    // UIGraphicsImageRenderer allocation, and preserves Orientation + Make/Model only.
    var cameraTiff: [CFString: Any] = [:]
    if let src = CGImageSourceCreateWithURL(url as CFURL, nil) {
      let props = CGImageSourceCopyPropertiesAtIndex(src, 0, nil) as NSDictionary?
      let (orientation, extractedTiff) = extractOrientationAndCameraTiff(from: props)
      cameraTiff = extractedTiff
      if let cgImage = CGImageSourceCreateImageAtIndex(src, 0, nil),
         canUseFastJpegPath(cgImage),
         writeJpeg(cgImage, to: dst, orientation: orientation, cameraTiff: cameraTiff)
      {
        cleanupIntermediate()
        return dst.path
      }
    }

    // Fallback for images with alpha transparency (e.g. transparent GIF/TIFF), HDR,
    // or non-RGB color spaces: composite over white into 8-bit sRGB upright pixels.
    guard
      let rawData = try? Data(contentsOf: url),
      let image = UIImage(data: rawData)
    else { return nil }
    let format = UIGraphicsImageRendererFormat()
    format.scale = image.scale
    format.opaque = true
    format.preferredRange = .standard
    let renderer = UIGraphicsImageRenderer(size: image.size, format: format)
    let upright = renderer.image { ctx in
      UIColor.white.setFill()
      ctx.fill(CGRect(origin: .zero, size: image.size))
      image.draw(in: CGRect(origin: .zero, size: image.size))
    }
    if let cgImage = upright.cgImage,
       writeJpeg(cgImage, to: dst, orientation: 1, cameraTiff: cameraTiff)
    {
      cleanupIntermediate()
      return dst.path
    }
    guard let jpeg = upright.jpegData(compressionQuality: 0.95) else { return nil }
    do {
      try jpeg.write(to: dst, options: .atomic)
      cleanupIntermediate()
      return dst.path
    } catch {
      try? FileManager.default.removeItem(at: dst)
      return nil
    }
  }

  private func readClipboardImages(completion: @escaping ([String]) -> Void) {
    let pb = UIPasteboard.general
    // Metadata-only check avoids triggering iOS 16+ paste permission banners
    // when the clipboard contains text or is empty.
    guard pb.hasImages else {
      completion([])
      return
    }
    let launchDir = launchIncomingDir

    // Single snapshot read of all pasteboard items (at most ONE iOS 16+ paste
    // prompt) so mixed multi-item clipboards (e.g. PNG item 0 + JPEG item 1)
    // keep every image without duplicating alternate representations.
    let items = pb.items
    let preferredTypes: [(String, String, Bool)] = [
      (UTType.png.identifier, "png", true),
      (UTType.jpeg.identifier, "jpg", true),
      (UTType.webP.identifier, "webp", true),
      (UTType.heic.identifier, "heic", false),
      (UTType.heif.identifier, "heif", false),
      (UTType.tiff.identifier, "tiff", false),
    ]

    enum ClipboardEntry {
      case raw(Data, String, Bool)
      case image(UIImage)
    }

    var entries: [ClipboardEntry] = []
    for item in items {
      var matched = false
      for (typeId, ext, isDirect) in preferredTypes {
        if let data = item[typeId] as? Data,
           !data.isEmpty,
           Int64(data.count) <= Self.maxIncomingBytes
        {
          entries.append(.raw(data, ext, isDirect))
          matched = true
          break
        }
        if let image = item[typeId] as? UIImage {
          entries.append(.image(image))
          matched = true
          break
        }
      }
      if !matched, let fallbackImage = item.values.first(where: { $0 is UIImage }) as? UIImage {
        entries.append(.image(fallbackImage))
      }
    }

    guard !entries.isEmpty else {
      completion([])
      return
    }

    incomingQueue.async {
      let paths = entries.compactMap { entry -> String? in
        autoreleasepool {
          switch entry {
          case let .raw(data, ext, isDirect):
            guard let written = Self.writeClipboardBytes(data, ext: ext, in: launchDir) else {
              return nil
            }
            if isDirect {
              return written
            }
            return Self.prepareIncomingImage(URL(fileURLWithPath: written), in: launchDir)
          case let .image(image):
            // Render upright pixels so UIImage.imageOrientation is baked in.
            let format = UIGraphicsImageRendererFormat()
            format.scale = image.scale
            format.opaque = false
            format.preferredRange = .standard
            let upright = UIGraphicsImageRenderer(size: image.size, format: format).image { _ in
              image.draw(in: CGRect(origin: .zero, size: image.size))
            }
            guard let png = upright.pngData(),
                  Int64(png.count) <= Self.maxIncomingBytes
            else { return nil }
            return Self.writeClipboardBytes(png, ext: "png", in: launchDir)
          }
        }
      }
      DispatchQueue.main.async { completion(paths) }
    }
  }

  private static func writeClipboardBytes(_ data: Data, ext: String, in dir: URL) -> String? {
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let dst = dir.appendingPathComponent(uniqueFileName(stem: "clipboard", ext: ext))
    do {
      try data.write(to: dst, options: .atomic)
      return dst.path
    } catch {
      try? FileManager.default.removeItem(at: dst)
      return nil
    }
  }

  private static func saveImageToPhotos(path: String, completion: @escaping (Bool) -> Void) {
    let url = URL(fileURLWithPath: path)
    guard FileManager.default.fileExists(atPath: url.path) else {
      completion(false)
      return
    }
    // Write-only authorization: pairs with NSPhotoLibraryAddUsageDescription only.
    PHPhotoLibrary.requestAuthorization(for: .addOnly) { status in
      guard status == .authorized || status == .limited else {
        completion(false)
        return
      }
      PHPhotoLibrary.shared().performChanges({
        PHAssetChangeRequest.creationRequestForAssetFromImage(atFileURL: url)
      }) { success, _ in
        completion(success)
      }
    }
  }

  /// Checks whether iOS currently restricts cellular/wireless data for this app.
  /// On China-mainland (`CH/A`) devices, fresh installs start in `.restricted`,
  /// whereas other regions start in `.notRestricted`. Does not trigger any prompt.
  private static func checkWirelessDataRestricted(completion: @escaping (Bool) -> Void) {
    let cellular = CTCellularData()
    var replied = false
    var timeoutWork: DispatchWorkItem?
    func finish(_ value: Bool) {
      DispatchQueue.main.async {
        guard !replied else { return }
        replied = true
        timeoutWork?.cancel()
        timeoutWork = nil
        cellular.cellularDataRestrictionDidUpdateNotifier = nil
        completion(value)
      }
    }
    let work = DispatchWorkItem {
      let regionIsCN = Locale.current.region?.identifier == "CN"
      finish(regionIsCN)
    }
    timeoutWork = work
    // Register notifier before reading initial state to avoid missing an update in between.
    cellular.cellularDataRestrictionDidUpdateNotifier = { state in
      switch state {
      case .restricted:
        finish(true)
      case .notRestricted:
        finish(false)
      case .restrictedStateUnknown:
        break
      @unknown default:
        break
      }
    }
    switch cellular.restrictedState {
    case .restricted:
      finish(true)
    case .notRestricted:
      finish(false)
    case .restrictedStateUnknown:
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.35, execute: work)
    @unknown default:
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.35, execute: work)
    }
  }

  private static func sanitizeExtension(_ raw: String) -> String {
    let cleaned = raw.lowercased().filter { $0.isASCII && ($0.isLetter || $0.isNumber) }
    return String(cleaned.prefix(8))
  }

  private static func sanitizeStem(_ raw: String) -> String {
    let cleaned = raw.filter { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-" || $0 == "_") }
    let trimmed = String(cleaned.prefix(40))
    return trimmed.isEmpty ? "image" : trimmed
  }

  private static func uniqueFileName(stem: String, ext: String) -> String {
    let suffix = String(UUID().uuidString.prefix(8)).lowercased()
    return ext.isEmpty ? "\(stem)-\(suffix)" : "\(stem)-\(suffix).\(ext)"
  }

  func didInitializeImplicitFlutterEngine(_ engineBridge: FlutterImplicitEngineBridge) {
    GeneratedPluginRegistrant.register(with: engineBridge.pluginRegistry)
    let messenger = engineBridge.applicationRegistrar.messenger()

    FlutterMethodChannel(
      name: "com.lollipopkit.unseen/app_icon",
      binaryMessenger: messenger
    ).setMethodCallHandler { call, result in
      // Every icon set is named AppIcon-<name>.
      let prefix = "AppIcon-"
      let icons = Bundle.main.object(forInfoDictionaryKey: "CFBundleIcons") as? [String: Any]
      let primary = (icons?["CFBundlePrimaryIcon"] as? [String: Any])?["CFBundleIconName"] as? String
      switch call.method {
      case "get":
        result((UIApplication.shared.alternateIconName ?? primary).map { String($0.dropFirst(prefix.count)) })
      case "set":
        let alternates = icons?["CFBundleAlternateIcons"] as? [String: Any] ?? [:]
        let name = prefix + (call.arguments as? String ?? "")
        guard name == primary || alternates[name] != nil else {
          result(FlutterError(code: "app_icon", message: "No app icon named \(name)", details: nil))
          return
        }
        UIApplication.shared.setAlternateIconName(name == primary ? nil : name) { error in
          DispatchQueue.main.async {
            result(error.map { FlutterError(code: "app_icon", message: $0.localizedDescription, details: nil) })
          }
        }
      default:
        result(FlutterMethodNotImplemented)
      }
    }

    let channel = FlutterMethodChannel(
      name: "com.lollipopkit.unseen/platform",
      binaryMessenger: messenger
    )
    platformChannel = channel
    channel.setMethodCallHandler { [weak self] call, result in
      switch call.method {
      case "pickMedia":
        guard let self else {
          result([String]())
          return
        }
        let args = call.arguments as? [String: Any]
        let multiple = args?["multiple"] as? Bool ?? true
        let allowVideo = args?["allowVideo"] as? Bool ?? true
        self.presentMediaPicker(multiple: multiple, allowVideo: allowVideo, result: result)
      case "copyImage":
        guard
          let args = call.arguments as? [String: Any],
          let path = args["path"] as? String,
          let data = try? Data(contentsOf: URL(fileURLWithPath: path))
        else {
          result(false)
          return
        }
        let ext = (path as NSString).pathExtension.lowercased()
        let typeId = (ext == "jpg" || ext == "jpeg") ? UTType.jpeg.identifier : UTType.png.identifier
        UIPasteboard.general.setData(data, forPasteboardType: typeId)
        result(true)
      case "readClipboardImage":
        guard let self else {
          result([String]())
          return
        }
        self.readClipboardImages { paths in
          result(paths)
        }
      case "saveImage":
        guard
          let args = call.arguments as? [String: Any],
          let path = args["path"] as? String
        else {
          result(false)
          return
        }
        Self.saveImageToPhotos(path: path) { ok in
          DispatchQueue.main.async { result(ok) }
        }
      case "prepareImage":
        guard
          let self,
          let args = call.arguments as? [String: Any],
          let path = args["path"] as? String
        else {
          result(nil)
          return
        }
        let launchDir = self.launchIncomingDir
        let url = URL(fileURLWithPath: path)
        self.incomingQueue.async {
          let prepared = autoreleasepool {
            Self.prepareIncomingImage(url, in: launchDir)
          }
          DispatchQueue.main.async { result(prepared) }
        }
      case "isWirelessDataRestricted":
        Self.checkWirelessDataRestricted { restricted in
          result(restricted)
        }
      case "getIncomingFiles":
        self?.dartReady = true
        let items = self?.pendingIncoming ?? []
        self?.pendingIncoming.removeAll()
        result(items)
      default:
        result(FlutterMethodNotImplemented)
      }
    }
  }
}
