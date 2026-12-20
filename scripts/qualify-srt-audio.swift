// Decodes generated joined HLS fragments offline. An optional separate
// mode measures muted AVPlayer on the qualification loopback origin.
import AVFoundation
import Foundation

@main
struct AudioCheck {
    enum Problem: Error {
        case tracks, reader, noData, backwards, layout
    }

    static func decode(_ asset: AVAsset, _ track: AVAssetTrack, video: Bool) async throws -> Int {
        let reader = try AVAssetReader(asset: asset)
        let settings: [String: Any] = video
            ? [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange]
            : [AVFormatIDKey: kAudioFormatLinearPCM, AVLinearPCMBitDepthKey: 16,
               AVLinearPCMIsFloatKey: false, AVLinearPCMIsNonInterleaved: false]
        let output = AVAssetReaderTrackOutput(track: track, outputSettings: settings)
        guard reader.canAdd(output) else { throw Problem.reader }
        var previous = CMTime.invalid
        var count = 0
        var pcm = Data()
        func consume(_ sample: CMSampleBuffer) throws {
            let time = CMSampleBufferGetPresentationTimeStamp(sample)
            guard time.isNumeric, !previous.isValid || time > previous else { throw Problem.backwards }
            previous = time
            let frames = CMSampleBufferGetNumSamples(sample)
            guard frames > 0 else { throw Problem.noData }
            if video {
                guard CMSampleBufferGetImageBuffer(sample) != nil else { throw Problem.noData }
            } else {
                guard let format = CMSampleBufferGetFormatDescription(sample),
                      let buffer = CMSampleBufferGetDataBuffer(sample),
                      let description = CMAudioFormatDescriptionGetStreamBasicDescription(format)?.pointee,
                      description.mSampleRate == 48_000,
                      description.mChannelsPerFrame == 2,
                      CMSampleBufferGetTotalSampleSize(sample) == frames * 4
                else { throw Problem.layout }
                let size = frames * 4
                guard pcm.count + size < 16 << 20 else { throw Problem.layout }
                var block = Data(count: size)
                let status = try block.withUnsafeMutableBytes { bytes in
                    guard let address = bytes.baseAddress else { throw Problem.noData }
                    return CMBlockBufferCopyDataBytes(buffer, atOffset: 0, dataLength: size, destination: address)
                }
                guard status == noErr else { throw Problem.layout }
                pcm.append(block)
            }
            count += frames
        }
        if #available(macOS 26.0, iOS 26.0, *) {
            let provider = reader.outputProvider(for: output)
            try reader.start()
            while let ready = try await provider.next() {
                try ready.withUnsafeSampleBuffer { try consume($0) }
            }
        } else {
            reader.add(output)
            guard reader.startReading() else { throw Problem.reader }
            while let sample = output.copyNextSampleBuffer() {
                try consume(sample)
            }
        }
        guard reader.status == .completed, count > 0 else { throw Problem.reader }
        if !video {
            try pcm.write(to: URL(fileURLWithPath: "apple.s16le"), options: .withoutOverwriting)
        }
        return count
    }

    // Muted, in-process AVPlayer. The harness supplies only its isolated
    // loopback port and bounded duration. No GUI or display is needed.
    @MainActor static func playback() async throws {
        let tls = CommandLine.arguments[1] == "--player-h2"
        guard let port = UInt16(CommandLine.arguments[2]), port > 30500,
              let seconds = Int(CommandLine.arguments[3]), (1...60).contains(seconds),
              let url = URL(string: tls ? "https://127.0.0.1:\(port)/live-hls/live/event-audio/index.m3u8"
                                        : "http://127.0.0.1:\(port)/live/event-audio/index.m3u8")
        else { throw Problem.layout }
        let asset = AVURLAsset(url: url)
        let item = AVPlayerItem(asset: asset)
        let player = AVPlayer(playerItem: item)
        player.isMuted = true
        player.volume = 0
        player.play()
        defer { player.pause() }
        var last: Double?
        var progress = 0.0
        var startup = -1
        var idle = 0
        var maxIdle = 0
        var maxSkip = 0.0
        var maxSkipAt = -1
        var stalls = 0
        var firstStall = -1
        // Use elapsed time so task scheduling delay cannot accumulate
        // into a false stall after the finite source has already stopped.
        let clock = ContinuousClock()
        let began = clock.now
        var previousTick = 0
        for tick in 1...(seconds * 10) {
            try await clock.sleep(until: began.advanced(by: .milliseconds(tick * 100)))
            let elapsed = began.duration(to: clock.now).components
            let ms = Int(elapsed.seconds) * 1000 + Int(elapsed.attoseconds / 1_000_000_000_000_000)
            let interval = ms - previousTick
            if interval < 50 { continue }
            previousTick = ms
            if item.status == .failed || player.status == .failed {
                print("AVPlayer error code \((item.error as NSError?)?.code ?? 0)")
                throw Problem.reader
            }
            let at = player.currentTime().seconds
            guard at.isFinite else { continue }
            if let old = last {
                let dt = at - old
                if dt > 0.005 {
                    if startup == -1 { startup = ms }
                    else if dt <= 0.25 { progress += dt }
                    else if dt > maxSkip {
                        maxSkip = dt
                        maxSkipAt = ms
                    }
                    idle = 0
                } else if startup >= 0 {
                    if idle < 500 && idle + interval >= 500 {
                        stalls += 1
                        if firstStall == -1 { firstStall = ms - interval - idle }
                    }
                    idle += interval
                    maxIdle = max(maxIdle, idle)
                }
            }
            last = at
        }
        let errors: [AVPlayerItemErrorLogEvent]
        if #available(macOS 27.0, iOS 27.0, *) {
            errors = await item.errorLog?.events ?? []
        } else {
            errors = item.errorLog()?.events ?? []
        }
        let metrics: [String:Any] = ["played_ms": Int(progress * 1000), "first_motion_ms": startup,
                       "max_pause_ms": maxIdle, "max_step_ms": Int(maxSkip * 1000),
                       "max_step_at_ms": maxSkipAt, "first_stall_ms": firstStall,
                       "sampled_ms": previousTick, "stalls": stalls, "errors": errors.count,
                       "last_error": errors.last?.errorStatusCode ?? 0,
                       "last_comment": String((errors.last?.errorComment ?? "").prefix(180)),
                       "waiting": player.reasonForWaitingToPlay?.rawValue ?? ""]
        let data = try JSONSerialization.data(withJSONObject: metrics)
        print(String(decoding: data, as: UTF8.self))
    }

    static func main() async {
        do {
            if CommandLine.arguments.count == 4 && ["--player", "--player-h2"].contains(CommandLine.arguments[1]) {
                try await playback()
                return
            }
            let asset = AVURLAsset(url: URL(fileURLWithPath: "hls.mp4"))
            let video = try await asset.loadTracks(withMediaType: .video).first
            guard let audio = try await asset.loadTracks(withMediaType: .audio).first,
                  (video == nil) == CommandLine.arguments.contains("--audio-only")
            else { throw Problem.tracks }
            let frames = try await decode(asset, audio, video: false)
            var pictures = 0
            if let video {
                pictures = try await decode(asset, video, video: true)
            }
            print("{\"pcm_frames\":\(frames),\"pictures\":\(pictures)}")
        } catch {
            print("AVFoundation decoder refused generated fragments (\(error))")
            exit(1)
        }
    }
}
