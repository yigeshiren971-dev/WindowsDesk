import UIKit
import Flutter
import AVFoundation
import CoreVideo
import CoreMedia
import Photos

@main
@objc class AppDelegate: FlutterAppDelegate {
  private var methodChannel: FlutterMethodChannel?

  override func application(
    _ application: UIApplication,
    didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?
  ) -> Bool {
    GeneratedPluginRegistrant.register(with: self)
    dummyMethodToEnforceBundling()

    if let controller = window?.rootViewController as? FlutterViewController {
      let channel = FlutterMethodChannel(
        name: "mChannel",
        binaryMessenger: controller.binaryMessenger
      )
      channel.setMethodCallHandler { call, result in
        switch call.method {
        case "start_ios_recording":
          IosScreenRecorder.shared.startRecording()
          result(true)
        case "save_recordings_to_gallery":
          let customDir = call.arguments as? String
          IosScreenRecorder.shared.stopAndSaveToPhotos(customDir: customDir) { savedCount in
            result(savedCount)
          }
        default:
          result(false)
        }
      }
      methodChannel = channel
    }

    // Recover and export any finished MP4 recordings left from a previous session
    DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 2.0) {
      IosScreenRecorder.shared.recoverStaleRecordingsIfNeeded()
    }

    return super.application(application, didFinishLaunchingWithOptions: launchOptions)
  }

  override func applicationWillTerminate(_ application: UIApplication) {
    IosScreenRecorder.shared.flushOnTerminate()
    super.applicationWillTerminate(application)
  }

  public func dummyMethodToEnforceBundling() {
    dummy_method_to_enforce_bundling()
    session_get_rgba(nil, 0)
    rustdesk_register_ios_rgba_callback(nil)
  }
}

final class IosScreenRecorder {
  static let shared = IosScreenRecorder()

  private let recorderQueue = DispatchQueue(
    label: "com.windowsdesk.ios.screenrecorder",
    qos: .userInitiated
  )
  private let stateLock = NSLock()
  private var isRecordingFlag: Bool = false
  private var pendingFrames: Int = 0
  private var lastCaptureWallTime: CFTimeInterval = 0

  private var writer: AVAssetWriter?
  private var writerInput: AVAssetWriterInput?
  private var adaptor: AVAssetWriterInputPixelBufferAdaptor?
  private var currentFileURL: URL?
  private var completedSegments: [URL] = []

  private var currentWidth: Int = 0
  private var currentHeight: Int = 0
  private var frameCount: Int = 0
  private var startWallTime: CFTimeInterval = 0
  private var lastAppendWallTime: CFTimeInterval = 0
  private var lastPtsMs: Int64 = -1
  private var lastPixelBuffer: CVPixelBuffer?
  private var keepAliveTimer: DispatchSourceTimer?

  private init() {}

  private var recordingsWorkDir: URL {
    let dir = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
      .appendingPathComponent("WindowsDeskRecordings", isDirectory: true)
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    return dir
  }

  func startRecording() {
    recorderQueue.async {
      self.stateLock.lock()
      if self.isRecordingFlag {
        self.stateLock.unlock()
        return
      }
      self.isRecordingFlag = true
      self.pendingFrames = 0
      self.lastCaptureWallTime = 0
      self.stateLock.unlock()

      self.resetWriterState()
      self.startKeepAliveTimer()

      rustdesk_register_ios_rgba_callback({ _, buffer, len, width, height, stride in
        guard let buffer = buffer else { return }
        IosScreenRecorder.shared.onRgbaFrame(
          buffer: buffer,
          len: Int(len),
          width: Int(width),
          height: Int(height),
          stride: Int(stride)
        )
      })
    }
  }

  func onRgbaFrame(
    buffer: UnsafePointer<UInt8>,
    len: Int,
    width: Int,
    height: Int,
    stride: Int
  ) {
    guard width >= 16, height >= 16 else { return }
    let srcStride = max(stride, width * 4)
    let requiredBytes = srcStride * height
    guard len >= requiredBytes else { return }

    let now = CACurrentMediaTime()
    stateLock.lock()
    if !isRecordingFlag || pendingFrames >= 2 || (now - lastCaptureWallTime) < 0.030 {
      stateLock.unlock()
      return
    }
    pendingFrames += 1
    lastCaptureWallTime = now
    stateLock.unlock()

    let frameData = Data(bytes: buffer, count: requiredBytes)
    recorderQueue.async {
      defer {
        self.stateLock.lock()
        self.pendingFrames = max(0, self.pendingFrames - 1)
        self.stateLock.unlock()
      }
      self.processFrame(data: frameData, rawW: width, rawH: height, srcStride: srcStride)
    }
  }

  private func processFrame(data: Data, rawW: Int, rawH: Int, srcStride: Int) {
    stateLock.lock()
    let active = isRecordingFlag
    stateLock.unlock()
    guard active else { return }

    let maxDim = 1920.0
    let scale = min(1.0, min(maxDim / Double(rawW), maxDim / Double(rawH)))
    let encW = max(16, Int(Double(rawW) * scale) & ~1)
    let encH = max(16, Int(Double(rawH) * scale) & ~1)

    if writer == nil || encW != currentWidth || encH != currentHeight {
      if writer != nil {
        finalizeCurrentWriterSync()
      }
      if !setupWriter(width: encW, height: encH) {
        return
      }
    }

    guard let writer = writer,
          writer.status == .writing,
          let input = writerInput,
          let adaptor = adaptor,
          input.isReadyForMoreMediaData else {
      return
    }

    guard let pb = makePixelBuffer(
      from: data,
      rawW: rawW,
      rawH: rawH,
      encW: encW,
      encH: encH,
      srcStride: srcStride,
      pool: adaptor.pixelBufferPool
    ) else {
      return
    }

    let now = CACurrentMediaTime()
    let ptsMs: Int64
    if frameCount == 0 {
      startWallTime = now
      ptsMs = 0
    } else {
      let elapsedMs = Int64((now - startWallTime) * 1000.0)
      ptsMs = max(lastPtsMs + 16, elapsedMs)
    }

    let cmTime = CMTime(value: ptsMs, timescale: 1000)
    if adaptor.append(pb, withPresentationTime: cmTime) {
      lastPtsMs = ptsMs
      lastAppendWallTime = now
      lastPixelBuffer = pb
      frameCount += 1
    }
  }

  private func setupWriter(width: Int, height: Int) -> Bool {
    let formatter = DateFormatter()
    formatter.dateFormat = "yyyyMMdd_HHmmss_SSS"
    let name = "WindowsDesk_\(formatter.string(from: Date()))_\(UUID().uuidString.prefix(6)).mp4"
    let url = recordingsWorkDir.appendingPathComponent(name)
    try? FileManager.default.removeItem(at: url)

    do {
      let newWriter = try AVAssetWriter(outputURL: url, fileType: .mp4)
      let bitrate = max(2_000_000, width * height * 4)
      let videoSettings: [String: Any] = [
        AVVideoCodecKey: AVVideoCodecType.h264,
        AVVideoWidthKey: width,
        AVVideoHeightKey: height,
        AVVideoCompressionPropertiesKey: [
          AVVideoAverageBitRateKey: bitrate,
          AVVideoMaxKeyFrameIntervalKey: 30
        ]
      ]
      let input = AVAssetWriterInput(mediaType: .video, outputSettings: videoSettings)
      input.expectsMediaDataInRealTime = true

      let attrs: [String: Any] = [
        kCVPixelBufferPixelFormatTypeKey as String: Int(kCVPixelFormatType_32BGRA),
        kCVPixelBufferWidthKey as String: width,
        kCVPixelBufferHeightKey as String: height,
        kCVPixelBufferIOSurfacePropertiesKey as String: [:]
      ]
      let newAdaptor = AVAssetWriterInputPixelBufferAdaptor(
        assetWriterInput: input,
        sourcePixelBufferAttributes: attrs
      )
      guard newWriter.canAdd(input) else { return false }
      newWriter.add(input)
      guard newWriter.startWriting() else { return false }
      newWriter.startSession(atSourceTime: .zero)

      self.writer = newWriter
      self.writerInput = input
      self.adaptor = newAdaptor
      self.currentFileURL = url
      self.currentWidth = width
      self.currentHeight = height
      self.frameCount = 0
      self.lastPtsMs = -1
      self.lastPixelBuffer = nil
      return true
    } catch {
      return false
    }
  }

  private func makePixelBuffer(
    from data: Data,
    rawW: Int,
    rawH: Int,
    encW: Int,
    encH: Int,
    srcStride: Int,
    pool: CVPixelBufferPool?
  ) -> CVPixelBuffer? {
    var pixelBufferOut: CVPixelBuffer?
    var status: CVReturn = kCVReturnError
    if let pool = pool {
      status = CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &pixelBufferOut)
    }
    if status != kCVReturnSuccess || pixelBufferOut == nil {
      let attrs: [CFString: Any] = [
        kCVPixelBufferCGImageCompatibilityKey: true,
        kCVPixelBufferCGBitmapContextCompatibilityKey: true
      ]
      status = CVPixelBufferCreate(
        kCFAllocatorDefault,
        encW,
        encH,
        kCVPixelFormatType_32BGRA,
        attrs as CFDictionary,
        &pixelBufferOut
      )
    }
    guard status == kCVReturnSuccess, let pb = pixelBufferOut else { return nil }

    CVPixelBufferLockBaseAddress(pb, [])
    defer { CVPixelBufferUnlockBaseAddress(pb, []) }

    guard let dstBase = CVPixelBufferGetBaseAddress(pb) else { return nil }
    let dstStride = CVPixelBufferGetBytesPerRow(pb)

    if encW <= rawW && encH <= rawH && rawW <= 1920 && rawH <= 1920 {
      let copyRowBytes = min(encW * 4, min(srcStride, dstStride))
      data.withUnsafeBytes { rawBuf in
        guard let srcBase = rawBuf.baseAddress else { return }
        for row in 0..<encH {
          let srcRow = srcBase.advanced(by: row * srcStride)
          let dstRow = dstBase.advanced(by: row * dstStride)
          memcpy(dstRow, srcRow, copyRowBytes)
        }
      }
      return pb
    }

    let colorSpace = CGColorSpaceCreateDeviceRGB()
    let bitmapInfo = CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.noneSkipFirst.rawValue
    guard let provider = CGDataProvider(data: data as CFData),
          let cgImg = CGImage(
            width: rawW,
            height: rawH,
            bitsPerComponent: 8,
            bitsPerPixel: 32,
            bytesPerRow: srcStride,
            space: colorSpace,
            bitmapInfo: CGBitmapInfo(rawValue: bitmapInfo),
            provider: provider,
            decode: nil,
            shouldInterpolate: true,
            intent: .defaultIntent
          ),
          let ctx = CGContext(
            data: dstBase,
            width: encW,
            height: encH,
            bitsPerComponent: 8,
            bytesPerRow: dstStride,
            space: colorSpace,
            bitmapInfo: bitmapInfo
          ) else {
      return nil
    }
    ctx.interpolationQuality = .medium
    ctx.draw(cgImg, in: CGRect(x: 0, y: 0, width: encW, height: encH))
    return pb
  }

  private func startKeepAliveTimer() {
    stopKeepAliveTimer()
    let timer = DispatchSource.makeTimerSource(queue: recorderQueue)
    timer.schedule(deadline: .now() + 0.25, repeating: 0.25)
    timer.setEventHandler { [weak self] in
      guard let self = self else { return }
      self.stateLock.lock()
      let active = self.isRecordingFlag
      self.stateLock.unlock()
      guard active,
            self.frameCount > 0,
            let pb = self.lastPixelBuffer,
            let writer = self.writer,
            writer.status == .writing,
            let input = self.writerInput,
            let adaptor = self.adaptor,
            input.isReadyForMoreMediaData else {
        return
      }
      let now = CACurrentMediaTime()
      if (now - self.lastAppendWallTime) >= 0.23 {
        let elapsedMs = Int64((now - self.startWallTime) * 1000.0)
        let ptsMs = max(self.lastPtsMs + 100, elapsedMs)
        if adaptor.append(pb, withPresentationTime: CMTime(value: ptsMs, timescale: 1000)) {
          self.lastPtsMs = ptsMs
          self.lastAppendWallTime = now
          self.frameCount += 1
        }
      }
    }
    timer.resume()
    keepAliveTimer = timer
  }

  private func stopKeepAliveTimer() {
    keepAliveTimer?.cancel()
    keepAliveTimer = nil
  }

  private func finalizeCurrentWriterSync() {
    guard let activeWriter = writer else { return }
    let fileURL = currentFileURL
    let writtenFrames = frameCount

    if writtenFrames == 1,
       let pb = lastPixelBuffer,
       let input = writerInput,
       let adaptor = adaptor,
       activeWriter.status == .writing {
      for _ in 0..<10 where !input.isReadyForMoreMediaData {
        Thread.sleep(forTimeInterval: 0.01)
      }
      if input.isReadyForMoreMediaData {
        let ptsMs = max(lastPtsMs + 120, 120)
        if adaptor.append(pb, withPresentationTime: CMTime(value: ptsMs, timescale: 1000)) {
          frameCount += 1
        }
      }
    }

    if activeWriter.status == .writing, frameCount > 0 {
      writerInput?.markAsFinished()
      let sem = DispatchSemaphore(value: 0)
      activeWriter.finishWriting {
        sem.signal()
      }
      _ = sem.wait(timeout: .now() + 10.0)
      if activeWriter.status == .completed, let url = fileURL {
        completedSegments.append(url)
      } else if let url = fileURL {
        try? FileManager.default.removeItem(at: url)
      }
    } else {
      activeWriter.cancelWriting()
      if let url = fileURL {
        try? FileManager.default.removeItem(at: url)
      }
    }

    writer = nil
    writerInput = nil
    adaptor = nil
    currentFileURL = nil
    currentWidth = 0
    currentHeight = 0
    frameCount = 0
    lastPtsMs = -1
    lastPixelBuffer = nil
  }

  private func resetWriterState() {
    stopKeepAliveTimer()
    writer = nil
    writerInput = nil
    adaptor = nil
    currentFileURL = nil
    completedSegments.removeAll()
    currentWidth = 0
    currentHeight = 0
    frameCount = 0
    lastPtsMs = -1
    lastPixelBuffer = nil
  }

  func flushOnTerminate() {
    rustdesk_register_ios_rgba_callback(nil)
    recorderQueue.sync {
      self.stateLock.lock()
      self.isRecordingFlag = false
      self.stateLock.unlock()
      self.stopKeepAliveTimer()
      self.finalizeCurrentWriterSync()
    }
  }

  func recoverStaleRecordingsIfNeeded() {
    stateLock.lock()
    let active = isRecordingFlag
    stateLock.unlock()
    if active { return }
    let urls = collectExportableMp4s(customDir: nil, onlyStale: true)
    guard !urls.isEmpty else { return }
    exportFilesToPhotoLibrary(urls: urls) { _ in }
  }

  func stopAndSaveToPhotos(customDir: String?, completion: @escaping (Int) -> Void) {
    var bgTask: UIBackgroundTaskIdentifier = .invalid
    DispatchQueue.main.syncIfNeeded {
      bgTask = UIApplication.shared.beginBackgroundTask(withName: "SaveScreenRecording") {
        if bgTask != .invalid {
          UIApplication.shared.endBackgroundTask(bgTask)
          bgTask = .invalid
        }
      }
    }

    rustdesk_register_ios_rgba_callback(nil)

    recorderQueue.async {
      self.stateLock.lock()
      self.isRecordingFlag = false
      self.stateLock.unlock()

      self.stopKeepAliveTimer()
      self.finalizeCurrentWriterSync()

      var candidateURLs = self.completedSegments
      self.completedSegments.removeAll()

      let extraURLs = self.collectExportableMp4s(customDir: customDir, onlyStale: false)
      var seen = Set(candidateURLs.map { $0.standardizedFileURL.path })
      for u in extraURLs {
        let p = u.standardizedFileURL.path
        if seen.insert(p).inserted {
          candidateURLs.append(u)
        }
      }

      guard !candidateURLs.isEmpty else {
        DispatchQueue.main.async {
          if bgTask != .invalid {
            UIApplication.shared.endBackgroundTask(bgTask)
            bgTask = .invalid
          }
          completion(0)
        }
        return
      }

      self.exportFilesToPhotoLibrary(urls: candidateURLs) { savedCount in
        DispatchQueue.main.async {
          if bgTask != .invalid {
            UIApplication.shared.endBackgroundTask(bgTask)
            bgTask = .invalid
          }
          completion(savedCount)
        }
      }
    }
  }

  private func collectExportableMp4s(customDir: String?, onlyStale: Bool) -> [URL] {
    let fm = FileManager.default
    var dirs: [URL] = [recordingsWorkDir]
    if let custom = customDir, !custom.isEmpty {
      dirs.append(URL(fileURLWithPath: custom, isDirectory: true))
    }
    if let docs = fm.urls(for: .documentDirectory, in: .userDomainMask).first {
      dirs.append(docs.appendingPathComponent("ScreenRecord", isDirectory: true))
      dirs.append(docs.appendingPathComponent("data/ScreenRecord", isDirectory: true))
    }

    var results: [URL] = []
    var seen = Set<String>()
    let now = Date()

    for dir in dirs {
      guard let items = try? fm.contentsOfDirectory(
        at: dir,
        includingPropertiesForKeys: [.fileSizeKey, .contentModificationDateKey],
        options: [.skipsHiddenFiles]
      ) else { continue }

      for item in items {
        let ext = item.pathExtension.lowercased()
        if ext == "webm" {
          // Clean up any unplayable WebM file generated by core auto-record on iOS
          try? fm.removeItem(at: item)
          continue
        }
        guard ext == "mp4" || ext == "mov" else { continue }
        let pathKey = item.standardizedFileURL.path
        guard seen.insert(pathKey).inserted else { continue }

        let vals = try? item.resourceValues(forKeys: [.fileSizeKey, .contentModificationDateKey])
        let size = vals?.fileSize ?? 0
        guard size > 0 else { continue }
        if onlyStale, let mtime = vals?.contentModificationDate, now.timeIntervalSince(mtime) < 10.0 {
          continue
        }
        results.append(item)
      }
    }
    return results
  }

  private func requestPhotosAddPermission(completion: @escaping (Bool) -> Void) {
    if #available(iOS 14, *) {
      let status = PHPhotoLibrary.authorizationStatus(for: .addOnly)
      if status == .authorized || status == .limited {
        completion(true)
        return
      }
      PHPhotoLibrary.requestAuthorization(for: .addOnly) { newStatus in
        completion(newStatus == .authorized || newStatus == .limited)
      }
    } else {
      let status = PHPhotoLibrary.authorizationStatus()
      if status == .authorized {
        completion(true)
        return
      }
      PHPhotoLibrary.requestAuthorization { newStatus in
        completion(newStatus == .authorized)
      }
    }
  }

  private func exportFilesToPhotoLibrary(urls: [URL], completion: @escaping (Int) -> Void) {
    requestPhotosAddPermission { granted in
      guard granted else {
        completion(0)
        return
      }
      DispatchQueue.global(qos: .userInitiated).async {
        var saved = 0
        for fileURL in urls {
          guard FileManager.default.fileExists(atPath: fileURL.path) else { continue }
          let sem = DispatchSemaphore(value: 0)
          var ok = false
          PHPhotoLibrary.shared().performChanges({
            PHAssetChangeRequest.creationRequestForAssetFromVideo(atFileURL: fileURL)
          }) { success, _ in
            ok = success
            sem.signal()
          }
          _ = sem.wait(timeout: .now() + 30.0)
          if ok {
            saved += 1
            try? FileManager.default.removeItem(at: fileURL)
          }
        }
        completion(saved)
      }
    }
  }
}

private extension DispatchQueue {
  func syncIfNeeded(_ block: () -> Void) {
    if Thread.isMainThread {
      block()
    } else {
      DispatchQueue.main.sync(execute: block)
    }
  }
}
