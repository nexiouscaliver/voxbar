#ifndef meeting_capture_bridge_h
#define meeting_capture_bridge_h

#include <stdint.h>

// C surface of the meeting capture bridge (meeting_capture.swift). Rust
// implements the callbacks in src/meetings/capture.rs.

// track: 0 = microphone, 1 = system audio. Samples are mono f32 at
// sample_rate; host_seconds is when the first sample was captured, on the
// clock meeting_capture_now() reads, so both tracks share one timeline.
typedef void (*MeetingAudioCallback)(void* context, int32_t track, const float* samples,
                                     int32_t count, double sample_rate, double host_seconds);

// code: see MeetingCaptureEvent in meeting_capture.swift.
typedef void (*MeetingEventCallback)(void* context, int32_t code, const char* detail);

#endif
