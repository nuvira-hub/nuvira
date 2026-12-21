// The screen as H.264 for the technician: each ReplayKit frame scaled down and
// then turned upright (longest side at most 1280: the extension may use about 50 MB) and
// encoded by the hardware encoder, at most 30 frames a second, without B-frames.
// The last picture is kept, so a keyframe can be sent when the screen stands
// still (ReplayKit sends frames only when something changes).

import CoreMedia
import CoreVideo
import Foundation
import ImageIO
import QuartzCore
import VideoToolbox

struct EncodedFrame {
    var avcc: Data
    var lengthSize: Int
    var sps: Data?
    var pps: Data?
    var keyframe: Bool
    var width: Int
    var height: Int
    var captureMicros: UInt64
    var encodeMicros: UInt32
}

final class ScreenEncoder {
    static let maxSide = 1280
    static let minInterval: CFTimeInterval = 1.0 / 30.0

    /// Called on the encoder's queue with every frame.
    var onFrame: ((EncodedFrame) -> Void)?

    private let queue = DispatchQueue(label: "dev.nuvirahub.encoder")
    private var session: VTCompressionSession?
    private var sessionSize = (0, 0)
    private var rotation: VTPixelRotationSession?
    private var transfer: VTPixelTransferSession?
    private var rotatedPool: CVPixelBufferPool?
    private var scaledPool: CVPixelBufferPool?
    private var poolSizes = ((0, 0), (0, 0))
    private var last: CVPixelBuffer?
    private var lastEncoded: CFTimeInterval = 0
    private var keyframeWanted = true

    /// A frame from ReplayKit (any thread).
    func encode(_ buffer: CVPixelBuffer, orientation: CGImagePropertyOrientation) {
        queue.async { [self] in
            let now = CACurrentMediaTime()
            if !keyframeWanted && now - lastEncoded < Self.minInterval { return }
            guard let upright = prepare(buffer, orientation: orientation) else { return }
            last = upright
            compress(upright, now: now)
        }
    }

    /// The next frame a keyframe; at once from the last picture if there is one.
    func requestKeyframe() {
        queue.async { [self] in
            keyframeWanted = true
            if let last { compress(last, now: CACurrentMediaTime()) }
        }
    }

    func stop() {
        queue.sync {
            if let session {
                VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
                VTCompressionSessionInvalidate(session)
            }
            if let rotation { VTPixelRotationSessionInvalidate(rotation) }
            if let transfer { VTPixelTransferSessionInvalidate(transfer) }
            session = nil
            rotation = nil
            transfer = nil
            last = nil
        }
    }

    // MARK: - Upright and scaled

    /// The rotation that shows the picture upright. `.left` and `.right` were the
    /// other way round at first (a guess): on an iPhone 12 in landscape the
    /// technician saw the picture upside down (B57, 2026-12-21).
    private static func rotationKey(_ orientation: CGImagePropertyOrientation) -> CFString? {
        switch orientation {
        case .left: return kVTRotation_CW90
        case .right: return kVTRotation_CCW90
        case .down: return kVTRotation_180
        default: return nil
        }
    }

    private static func even(_ v: Int) -> Int { max(2, v & ~1) }

    private func pool(_ width: Int, _ height: Int, format: OSType) -> CVPixelBufferPool? {
        var pool: CVPixelBufferPool?
        let attributes: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: format,
            kCVPixelBufferWidthKey: width,
            kCVPixelBufferHeightKey: height,
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
        ]
        CVPixelBufferPoolCreate(nil, [kCVPixelBufferPoolMinimumBufferCountKey: 2] as CFDictionary,
                                attributes as CFDictionary, &pool)
        return pool
    }

    private func buffer(from pool: CVPixelBufferPool?) -> CVPixelBuffer? {
        guard let pool else { return nil }
        var out: CVPixelBuffer?
        CVPixelBufferPoolCreatePixelBuffer(nil, pool, &out)
        return out
    }

    /// ReplayKit's frame scaled down first and then turned upright: the turn works
    /// on the small frame, so no full-size buffers are kept (memory of the extension).
    private func prepare(_ source: CVPixelBuffer, orientation: CGImagePropertyOrientation) -> CVPixelBuffer? {
        let format = CVPixelBufferGetPixelFormatType(source)
        let width = CVPixelBufferGetWidth(source)
        let height = CVPixelBufferGetHeight(source)
        let turn = Self.rotationKey(orientation)
        let sideways = orientation == .left || orientation == .right
        let scale = min(1.0, Double(Self.maxSide) / Double(max(width, height)))
        // The frame as ReplayKit gives it, scaled; then turned (sides swapped if sideways).
        let smallW = Self.even(Int(Double(width) * scale))
        let smallH = Self.even(Int(Double(height) * scale))
        let (outW, outH) = sideways ? (smallH, smallW) : (smallW, smallH)
        if poolSizes.0 != (smallW, smallH) || poolSizes.1 != (outW, outH) {
            scaledPool = pool(smallW, smallH, format: format)
            rotatedPool = turn == nil ? nil : pool(outW, outH, format: format)
            poolSizes = ((smallW, smallH), (outW, outH))
        }
        if turn != nil && rotatedPool == nil { rotatedPool = pool(outW, outH, format: format) }
        // Scaled into our own buffer (ReplayKit's must not be kept), unless it is turned
        // at full size straight into ours.
        var small = source
        if turn == nil || (smallW, smallH) != (width, height) {
            if transfer == nil {
                var session: VTPixelTransferSession?
                VTPixelTransferSessionCreate(allocator: nil, pixelTransferSessionOut: &session)
                transfer = session
            }
            guard let transfer, let scaled = buffer(from: scaledPool) else { return nil }
            guard VTPixelTransferSessionTransferImage(transfer, from: source, to: scaled) == noErr else { return nil }
            small = scaled
        }
        guard let turn else { return small }
        if rotation == nil {
            var session: VTPixelRotationSession?
            VTPixelRotationSessionCreate(kCFAllocatorDefault, &session)
            rotation = session
        }
        guard let rotation, let rotated = buffer(from: rotatedPool) else { return nil }
        VTSessionSetProperty(rotation, key: kVTPixelRotationPropertyKey_Rotation, value: turn)
        guard VTPixelRotationSessionRotateImage(rotation, small, rotated) == noErr else { return nil }
        return rotated
    }

    // MARK: - H.264

    private func makeSession(_ width: Int, _ height: Int) -> VTCompressionSession? {
        if let session {
            VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
            VTCompressionSessionInvalidate(session)
        }
        var created: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: nil, width: Int32(width), height: Int32(height), codecType: kCMVideoCodecType_H264,
            encoderSpecification: nil, imageBufferAttributes: nil, compressedDataAllocator: nil,
            outputCallback: nil, refcon: nil, compressionSessionOut: &created)
        guard status == noErr, let created else { return nil }
        let set = { (key: CFString, value: CFTypeRef) in _ = VTSessionSetProperty(created, key: key, value: value) }
        set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue)
        set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
        set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_Main_AutoLevel)
        set(kVTCompressionPropertyKey_AverageBitRate, NSNumber(value: 2_500_000))
        set(kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber(value: 30))
        // A keyframe at least every 10 s, besides the ones asked for.
        set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, NSNumber(value: 10))
        VTCompressionSessionPrepareToEncodeFrames(created)
        session = created
        sessionSize = (width, height)
        keyframeWanted = true
        return created
    }

    private func compress(_ buffer: CVPixelBuffer, now: CFTimeInterval) {
        let width = CVPixelBufferGetWidth(buffer)
        let height = CVPixelBufferGetHeight(buffer)
        guard let session = (sessionSize == (width, height) ? session : nil) ?? makeSession(width, height) else {
            return
        }
        let force = keyframeWanted
        keyframeWanted = false
        lastEncoded = now
        let captured = UInt64(Date().timeIntervalSince1970 * 1_000_000)
        let started = CACurrentMediaTime()
        let pts = CMTime(seconds: now, preferredTimescale: 1_000_000)
        let properties = force ? [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue] as CFDictionary : nil
        VTCompressionSessionEncodeFrame(
            session, imageBuffer: buffer, presentationTimeStamp: pts, duration: .invalid,
            frameProperties: properties, infoFlagsOut: nil
        ) { [weak self] status, _, sample in
            guard status == noErr, let sample, let self else { return }
            let micros = UInt32(max(0, (CACurrentMediaTime() - started) * 1_000_000))
            guard let frame = Self.frame(sample, width: width, height: height, captured: captured, micros: micros)
            else { return }
            self.onFrame?(frame)
        }
    }

    private static func frame(_ sample: CMSampleBuffer, width: Int, height: Int, captured: UInt64,
                              micros: UInt32) -> EncodedFrame? {
        guard let block = CMSampleBufferGetDataBuffer(sample) else { return nil }
        let length = CMBlockBufferGetDataLength(block)
        var avcc = Data(count: length)
        let copied = avcc.withUnsafeMutableBytes { raw in
            CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: raw.baseAddress!)
        }
        guard copied == kCMBlockBufferNoErr else { return nil }
        var keyframe = true
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
            as? [[CFString: Any]], let first = attachments.first,
            let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool {
            keyframe = !notSync
        }
        var lengthSize: Int32 = 4
        var sps: Data?
        var pps: Data?
        if let format = CMSampleBufferGetFormatDescription(sample) {
            for index in 0..<2 {
                var pointer: UnsafePointer<UInt8>?
                var size = 0
                let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format, parameterSetIndex: index, parameterSetPointerOut: &pointer, parameterSetSizeOut: &size,
                    parameterSetCountOut: nil, nalUnitHeaderLengthOut: &lengthSize)
                if status == noErr, let pointer, keyframe {
                    let set = Data(bytes: pointer, count: size)
                    if index == 0 { sps = set } else { pps = set }
                }
            }
        }
        return EncodedFrame(avcc: avcc, lengthSize: Int(lengthSize), sps: sps, pps: pps, keyframe: keyframe,
                            width: width, height: height, captureMicros: captured, encodeMicros: micros)
    }
}
