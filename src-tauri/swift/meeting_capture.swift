import AudioToolbox
import CoreAudio
import Foundation

// Meeting capture: everything the Mac plays (a global Core Audio process tap
// that excludes only VoxBar) plus the microphone, as two separate tracks.
//
// The tap reads audio before it reaches an output device, so speakers,
// wired headphones and AirPods all capture the same way, and nothing the
// user hears changes. Device switches do change the clocks, so both sources
// are rebuilt when the default devices change; the host timestamps let the
// Rust writer keep the tracks aligned across the gap.

private let micTrack: Int32 = 0
private let systemTrack: Int32 = 1

private enum MeetingCaptureEvent: Int32 {
    case systemRestarted = 1
    case micRestarted = 2
    case systemFailed = 3
    case micFailed = 4
    case systemReady = 5
    case micReady = 6
}

private struct CaptureError: Error { let message: String }

private func check(_ status: OSStatus, _ what: String) throws {
    guard status == noErr else { throw CaptureError(message: "\(what) failed (\(status))") }
}

private func address(
    _ selector: AudioObjectPropertySelector,
    _ scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal
) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress(
        mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain)
}

private func readObject(
    _ object: AudioObjectID, _ selector: AudioObjectPropertySelector
) -> AudioObjectID? {
    var addr = address(selector)
    var value = AudioObjectID(kAudioObjectUnknown)
    var size = UInt32(MemoryLayout<AudioObjectID>.size)
    guard AudioObjectGetPropertyData(object, &addr, 0, nil, &size, &value) == noErr,
        value != kAudioObjectUnknown
    else { return nil }
    return value
}

private func readString(
    _ object: AudioObjectID, _ selector: AudioObjectPropertySelector
) -> String? {
    var addr = address(selector)
    var value: Unmanaged<CFString>?
    var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
    guard AudioObjectGetPropertyData(object, &addr, 0, nil, &size, &value) == noErr else {
        return nil
    }
    return value?.takeRetainedValue() as String?
}

private func inputChannelCount(_ device: AudioObjectID) -> Int {
    var addr = address(kAudioDevicePropertyStreamConfiguration, kAudioObjectPropertyScopeInput)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(device, &addr, 0, nil, &size) == noErr, size > 0 else {
        return 0
    }
    let raw = UnsafeMutableRawPointer.allocate(
        byteCount: Int(size), alignment: MemoryLayout<AudioBufferList>.alignment)
    defer { raw.deallocate() }
    guard AudioObjectGetPropertyData(device, &addr, 0, nil, &size, raw) == noErr else { return 0 }
    let list = UnsafeMutableAudioBufferListPointer(
        raw.assumingMemoryBound(to: AudioBufferList.self))
    return list.reduce(0) { $0 + Int($1.mNumberChannels) }
}

private func inputDevice(named name: String) -> AudioObjectID? {
    var addr = address(kAudioHardwarePropertyDevices)
    let system = AudioObjectID(kAudioObjectSystemObject)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(system, &addr, 0, nil, &size) == noErr else { return nil }
    var devices = [AudioObjectID](
        repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
    guard AudioObjectGetPropertyData(system, &addr, 0, nil, &size, &devices) == noErr else {
        return nil
    }
    return devices.first {
        readString($0, kAudioObjectPropertyName) == name && inputChannelCount($0) > 0
    }
}

private func nominalSampleRate(_ device: AudioObjectID) -> Double {
    var addr = address(kAudioDevicePropertyNominalSampleRate)
    var rate: Double = 0
    var size = UInt32(MemoryLayout<Double>.size)
    AudioObjectGetPropertyData(device, &addr, 0, nil, &size, &rate)
    return rate
}

private func hostSeconds(_ hostTime: UInt64) -> Double {
    Double(AudioConvertHostTimeToNanos(hostTime)) / 1e9
}

/// One running IOProc on a device. HAL input is Float32, interleaved per
/// buffer; every channel is averaged down to mono.
private final class DeviceReader {
    let device: AudioObjectID
    let sampleRate: Double
    private var procID: AudioDeviceIOProcID?
    private var mono: [Float] = []

    init(
        device: AudioObjectID, queue: DispatchQueue,
        onAudio: @escaping (UnsafePointer<Float>, Int, Double, Double) -> Void
    ) throws {
        self.device = device
        let rate = nominalSampleRate(device)
        guard rate > 0 else { throw CaptureError(message: "device has no sample rate") }
        self.sampleRate = rate
        try check(
            AudioDeviceCreateIOProcIDWithBlock(&procID, device, queue) {
                [weak self] now, input, inputTime, _, _ in
                guard let self else { return }
                let buffers = UnsafeMutableAudioBufferListPointer(
                    UnsafeMutablePointer(mutating: input))
                var frames = 0
                var channels = 0
                for buffer in buffers where buffer.mNumberChannels > 0 && buffer.mData != nil {
                    let count =
                        Int(buffer.mDataByteSize) / MemoryLayout<Float>.size
                        / Int(buffer.mNumberChannels)
                    frames = frames == 0 ? count : min(frames, count)
                    channels += Int(buffer.mNumberChannels)
                }
                guard frames > 0, channels > 0 else { return }
                if self.mono.count < frames {
                    self.mono = [Float](repeating: 0, count: frames)
                }
                let scale = 1 / Float(channels)
                self.mono.withUnsafeMutableBufferPointer { out in
                    for i in 0..<frames { out[i] = 0 }
                    for buffer in buffers {
                        let width = Int(buffer.mNumberChannels)
                        guard width > 0,
                            let data = buffer.mData?.assumingMemoryBound(to: Float.self)
                        else { continue }
                        for i in 0..<frames {
                            for c in 0..<width { out[i] += data[i * width + c] * scale }
                        }
                    }
                    let stamp = inputTime.pointee
                    let host =
                        stamp.mFlags.contains(.hostTimeValid)
                        ? stamp.mHostTime : now.pointee.mHostTime
                    onAudio(out.baseAddress!, frames, rate, hostSeconds(host))
                }
            }, "opening the audio device")
        do {
            try check(AudioDeviceStart(device, procID), "starting the audio device")
        } catch {
            if let procID { AudioDeviceDestroyIOProcID(device, procID) }
            procID = nil
            throw error
        }
    }

    func stop() {
        guard let procID else { return }
        AudioDeviceStop(device, procID)
        AudioDeviceDestroyIOProcID(device, procID)
        self.procID = nil
    }
}

/// The global tap and the private aggregate device it is read through. The
/// aggregate holds only the tap: adding the output device would also bring in
/// that device's own inputs (a USB headset's mic) and mix them into the call.
@available(macOS 14.2, *)
private final class SystemTap {
    private var tap = AudioObjectID(kAudioObjectUnknown)
    private var aggregate = AudioObjectID(kAudioObjectUnknown)
    private var reader: DeviceReader?

    init(
        queue: DispatchQueue,
        onAudio: @escaping (UnsafePointer<Float>, Int, Double, Double) -> Void
    ) throws {
        do {
            // Leave VoxBar's own sounds out of the recording.
            var pid = getpid()
            var own = AudioObjectID(kAudioObjectUnknown)
            var addr = address(kAudioHardwarePropertyTranslatePIDToProcessObject)
            var size = UInt32(MemoryLayout<AudioObjectID>.size)
            AudioObjectGetPropertyData(
                AudioObjectID(kAudioObjectSystemObject), &addr,
                UInt32(MemoryLayout<pid_t>.size), &pid, &size, &own)
            let excluded = own == kAudioObjectUnknown ? [] : [own]

            let description = CATapDescription(stereoGlobalTapButExcludeProcesses: excluded)
            description.name = "VoxBar meeting"
            description.isPrivate = true
            description.muteBehavior = .unmuted
            try check(
                AudioHardwareCreateProcessTap(description, &tap), "creating the system audio tap")

            let config: [String: Any] = [
                kAudioAggregateDeviceNameKey: "VoxBar meeting",
                kAudioAggregateDeviceUIDKey: UUID().uuidString,
                kAudioAggregateDeviceIsPrivateKey: true,
                kAudioAggregateDeviceIsStackedKey: false,
                kAudioAggregateDeviceTapAutoStartKey: false,
                kAudioAggregateDeviceSubDeviceListKey: [] as [Any],
                kAudioAggregateDeviceTapListKey: [
                    [
                        kAudioSubTapUIDKey: description.uuid.uuidString,
                        kAudioSubTapDriftCompensationKey: true,
                    ] as [String: Any]
                ],
            ]
            try check(
                AudioHardwareCreateAggregateDevice(config as CFDictionary, &aggregate),
                "creating the capture device")
            reader = try DeviceReader(device: aggregate, queue: queue, onAudio: onAudio)
        } catch {
            stop()
            throw error
        }
    }

    func stop() {
        reader?.stop()
        reader = nil
        if aggregate != kAudioObjectUnknown {
            AudioHardwareDestroyAggregateDevice(aggregate)
            aggregate = AudioObjectID(kAudioObjectUnknown)
        }
        if tap != kAudioObjectUnknown {
            AudioHardwareDestroyProcessTap(tap)
            tap = AudioObjectID(kAudioObjectUnknown)
        }
    }
}

@available(macOS 14.2, *)
private final class MeetingCapture {
    private let context: UnsafeMutableRawPointer?
    private let audio: MeetingAudioCallback
    private let event: MeetingEventCallback
    private let micName: String?

    /// Owns the system source, the listeners and the watchdog.
    private let control = DispatchQueue(label: "voxbar.meeting.control")
    /// Owns the mic source. Separate because Core Audio can block without
    /// limit on a microphone (a pending or refused permission, a wedged
    /// Bluetooth device), and that must never stall the call's recording or
    /// its Stop.
    private let micControl = DispatchQueue(label: "voxbar.meeting.mic-control")
    private let micQueue = DispatchQueue(label: "voxbar.meeting.mic", qos: .userInitiated)
    private let systemQueue = DispatchQueue(label: "voxbar.meeting.system", qos: .userInitiated)

    private var system: SystemTap?
    private var mic: DeviceReader?
    private var stopped = false
    private var listeners: [(AudioObjectPropertyAddress, AudioObjectPropertyListenerBlock)] = []
    private var watchdog: DispatchSourceTimer?
    private var activity: NSObjectProtocol?

    /// Every callback into Rust passes this gate. Once closed, none runs, so
    /// the context can be freed even if a device never finishes stopping.
    private let gate = NSLock()
    private var closed = false

    private var systemRebuild: DispatchWorkItem?
    private var micRebuild: DispatchWorkItem?

    // Last callback per track, for the watchdog.
    private let beatLock = NSLock()
    private var micBeat = 0.0
    private var systemBeat = 0.0
    private var micBusy = false
    private var micRate: (AudioObjectID, Double)?

    init(
        context: UnsafeMutableRawPointer?, micName: String?,
        audio: @escaping MeetingAudioCallback, event: @escaping MeetingEventCallback
    ) {
        self.context = context
        self.micName = micName
        self.audio = audio
        self.event = event
    }

    private func now() -> Double { hostSeconds(AudioGetCurrentHostTime()) }

    private func emit(_ code: MeetingCaptureEvent, _ detail: String = "") {
        gate.lock()
        defer { gate.unlock() }
        guard !closed else { return }
        detail.withCString { event(context, code.rawValue, $0) }
    }

    private func deliver(
        _ track: Int32, _ samples: UnsafePointer<Float>, _ count: Int, _ rate: Double,
        _ host: Double
    ) {
        beat(track)
        gate.lock()
        defer { gate.unlock() }
        guard !closed else { return }
        audio(context, track, samples, Int32(count), rate, host)
    }

    private var isClosed: Bool {
        gate.lock()
        defer { gate.unlock() }
        return closed
    }

    private func beat(_ track: Int32) {
        beatLock.lock()
        if track == micTrack { micBeat = now() } else { systemBeat = now() }
        beatLock.unlock()
    }

    private func startSystem() throws {
        system?.stop()
        system = nil
        beat(systemTrack)
        system = try SystemTap(queue: systemQueue) { [weak self] samples, count, rate, host in
            self?.deliver(systemTrack, samples, count, rate, host)
        }
    }

    private func startMic() throws {
        mic?.stop()
        mic = nil
        beat(micTrack)
        let device =
            micName.flatMap(inputDevice(named:))
            ?? readObject(
                AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultInputDevice)
        guard let device else { throw CaptureError(message: "no microphone found") }
        mic = try DeviceReader(device: device, queue: micQueue) {
            [weak self] samples, count, rate, host in
            self?.deliver(micTrack, samples, count, rate, host)
        }
        emit(.micReady, readString(device, kAudioObjectPropertyName) ?? "")
    }

    /// The system track is the point of a meeting recording, so its failure
    /// fails the start. A missing mic only costs the user's own side.
    func start() throws {
        try control.sync {
            // Keep the Mac awake: idle sleep would end the recording.
            activity = ProcessInfo.processInfo.beginActivity(
                options: [.idleSystemSleepDisabled, .suddenTerminationDisabled],
                reason: "Recording a meeting")
            do {
                try startSystem()
            } catch {
                teardown()
                throw error
            }
            emit(.systemReady)
            restartMic(announce: false)
            listen(kAudioHardwarePropertyDefaultOutputDevice) { [weak self] in
                self?.scheduleSystemRebuild()
            }
            listen(kAudioHardwarePropertyDefaultInputDevice) { [weak self] in
                self?.scheduleMicRebuild()
            }
            startWatchdog()
        }
    }

    private func listen(
        _ selector: AudioObjectPropertySelector, _ handler: @escaping () -> Void
    ) {
        var addr = address(selector)
        let block: AudioObjectPropertyListenerBlock = { _, _ in handler() }
        if AudioObjectAddPropertyListenerBlock(
            AudioObjectID(kAudioObjectSystemObject), &addr, control, block) == noErr
        {
            listeners.append((addr, block))
        }
    }

    // A Bluetooth switch fires several changes in a row; act once it settles.
    private func scheduleSystemRebuild() {
        systemRebuild?.cancel()
        let work = DispatchWorkItem { [weak self] in self?.rebuildSystem() }
        systemRebuild = work
        control.asyncAfter(deadline: .now() + 0.4, execute: work)
    }

    private func scheduleMicRebuild() {
        micRebuild?.cancel()
        let work = DispatchWorkItem { [weak self] in self?.restartMic(announce: true) }
        micRebuild = work
        control.asyncAfter(deadline: .now() + 0.4, execute: work)
    }

    private func rebuildSystem() {
        guard !stopped else { return }
        do {
            try startSystem()
            emit(.systemRestarted)
        } catch {
            emit(.systemFailed, (error as? CaptureError)?.message ?? "\(error)")
        }
    }

    private func setMicBusy(_ busy: Bool) {
        beatLock.lock()
        micBusy = busy
        beatLock.unlock()
    }

    private func restartMic(announce: Bool) {
        setMicBusy(true)
        beat(micTrack)
        micControl.async { [self] in
            defer { setMicBusy(false) }
            guard !isClosed else { return }
            do {
                try startMic()
                if announce { emit(.micRestarted) }
            } catch {
                emit(.micFailed, (error as? CaptureError)?.message ?? "\(error)")
            }
            beatLock.lock()
            micRate = mic.map { ($0.device, $0.sampleRate) }
            beatLock.unlock()
            // Stopped while the device was opening.
            if isClosed {
                mic?.stop()
                mic = nil
            }
        }
    }

    /// Restart a source that stopped delivering (an unplugged device, a rate
    /// change mid-call, a failed earlier rebuild).
    private func startWatchdog() {
        let timer = DispatchSource.makeTimerSource(queue: control)
        timer.schedule(deadline: .now() + 2, repeating: 2)
        timer.setEventHandler { [weak self] in
            guard let self, !self.stopped else { return }
            let now = self.now()
            self.beatLock.lock()
            let micStale = !self.micBusy && now - self.micBeat > 4
            let systemStale = now - self.systemBeat > 4
            let micStuck = self.micBusy && now - self.micBeat > 4
            let micRate = self.micBusy ? nil : self.micRate
            self.beatLock.unlock()
            let rateChanged = micRate.map { nominalSampleRate($0.0) != $0.1 } ?? false
            if micStale || rateChanged { self.restartMic(announce: true) }
            // Opening a mic takes well under this unless it is blocked, which
            // Core Audio does silently. Say so now, not after the meeting.
            if micStuck {
                self.emit(.micFailed, "it is not responding. Check VoxBar's microphone permission")
            }
            if systemStale { self.rebuildSystem() }
        }
        timer.resume()
        watchdog = timer
    }

    private func teardown() {
        stopped = true
        watchdog?.cancel()
        watchdog = nil
        systemRebuild?.cancel()
        micRebuild?.cancel()
        for (addr, block) in listeners {
            var addr = addr
            AudioObjectRemovePropertyListenerBlock(
                AudioObjectID(kAudioObjectSystemObject), &addr, control, block)
        }
        listeners = []
        system?.stop()
        system = nil
        if let activity { ProcessInfo.processInfo.endActivity(activity) }
        activity = nil
    }

    /// After this returns no callback runs, so the Rust context can be freed.
    func stop() {
        gate.lock()
        closed = true
        gate.unlock()
        // Bounded: a wedged device finishes (or not) on its own queue. The
        // blocks hold self, so nothing they touch goes away early.
        let done = DispatchGroup()
        control.async(group: done) { self.teardown() }
        micControl.async(group: done) {
            self.mic?.stop()
            self.mic = nil
        }
        _ = done.wait(timeout: .now() + 3)
    }
}

@_cdecl("meeting_capture_supported")
public func meetingCaptureSupported() -> Int32 {
    if #available(macOS 14.2, *) { return 1 }
    return 0
}

@_cdecl("meeting_capture_now")
public func meetingCaptureNow() -> Double {
    hostSeconds(AudioGetCurrentHostTime())
}

/// Returns an opaque handle, or null with `error` set to a string the caller
/// frees with free().
@_cdecl("meeting_capture_start")
public func meetingCaptureStart(
    _ context: UnsafeMutableRawPointer?,
    _ micName: UnsafePointer<CChar>?,
    _ audio: @escaping MeetingAudioCallback,
    _ event: @escaping MeetingEventCallback,
    _ error: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>
) -> UnsafeMutableRawPointer? {
    guard #available(macOS 14.2, *) else {
        error.pointee = strdup("Recording meetings needs macOS 14.2 or later")
        return nil
    }
    let capture = MeetingCapture(
        context: context, micName: micName.map { String(cString: $0) }, audio: audio, event: event)
    do {
        try capture.start()
        return Unmanaged.passRetained(capture).toOpaque()
    } catch let failure {
        error.pointee = strdup((failure as? CaptureError)?.message ?? "\(failure)")
        return nil
    }
}

@_cdecl("meeting_capture_stop")
public func meetingCaptureStop(_ handle: UnsafeMutableRawPointer) {
    guard #available(macOS 14.2, *) else { return }
    Unmanaged<MeetingCapture>.fromOpaque(handle).takeRetainedValue().stop()
}
