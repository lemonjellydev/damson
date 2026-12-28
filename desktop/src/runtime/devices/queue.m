#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#include <stdatomic.h>

enum { Buffers = 3, Samples = 160, Bytes = Samples * sizeof(int16_t) };

// The user may leave the system prompt open past the end of the call.
// Its completion never captures a device, stream or call.
int damson_mic_permission(bool request) {
    @autoreleasepool {
        static atomic_bool asking;
        NSString *usage = [NSBundle.mainBundle objectForInfoDictionaryKey:@"NSMicrophoneUsageDescription"];
        if (![usage isKindOfClass:NSString.class] || !usage.length) return 4;
        switch ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio]) {
            case AVAuthorizationStatusAuthorized: return 0;
            case AVAuthorizationStatusDenied: return 2;
            case AVAuthorizationStatusRestricted: return 3;
            case AVAuthorizationStatusNotDetermined:
                if (request && !atomic_exchange(&asking, true)) {
                    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio
                        completionHandler:^(BOOL granted) {
                            (void)granted;
                            atomic_store(&asking, false);
                        }];
                }
                return 1;
            default: return 3;
        }
    }
}

// Callbacks publish returned buffers on one serial queue. Only the owner
// thread reads, fills and resubmits them. No callback refers to Rust data.
@interface DamsonAudio : NSObject {
@public
    AudioQueueRef queue;
    dispatch_queue_t serial;
    dispatch_semaphore_t ready;
    AudioQueueBufferRef buffers[Buffers];
    AudioQueueBufferRef current;
    unsigned first, count;
    bool capture, closing;
}
- (void)received:(AudioQueueBufferRef)buffer;
@end

@implementation DamsonAudio
- (void)received:(AudioQueueBufferRef)buffer {
    if (closing || count >= Buffers) return;
    buffers[(first + count) % Buffers] = buffer;
    count++;
    dispatch_semaphore_signal(ready);
}
@end

static bool dispose(DamsonAudio *device) {
    dispatch_sync(device->serial, ^{ device->closing = true; });
    return AudioQueueDispose(device->queue, true) == noErr;
}

int damson_queue_open(bool capture, CFTypeRef *handle) {
    @autoreleasepool {
        DamsonAudio *device = [DamsonAudio new];
        device->capture = capture;
        device->serial = dispatch_queue_create("damson.audio", DISPATCH_QUEUE_SERIAL);
        device->ready = dispatch_semaphore_create(0);
        AudioStreamBasicDescription format = {
            .mSampleRate = 16000,
            .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kLinearPCMFormatFlagIsSignedInteger | kLinearPCMFormatFlagIsPacked,
            .mBytesPerPacket = 2,
            .mFramesPerPacket = 1,
            .mBytesPerFrame = 2,
            .mChannelsPerFrame = 1,
            .mBitsPerChannel = 16,
        };
        OSStatus result;
        if (capture) {
            result = AudioQueueNewInputWithDispatchQueue(&device->queue, &format, 0,
                device->serial, ^(AudioQueueRef q, AudioQueueBufferRef b,
                                  const AudioTimeStamp *time, UInt32 n,
                                  const AudioStreamPacketDescription *packets) {
                    (void)q; (void)time; (void)n; (void)packets;
                    [device received:b];
                });
        } else {
            result = AudioQueueNewOutputWithDispatchQueue(&device->queue, &format, 0,
                device->serial, ^(AudioQueueRef q, AudioQueueBufferRef b) {
                    (void)q;
                    [device received:b];
                });
        }
        if (result != noErr) return 1;
        for (int i = 0; i < Buffers; ++i) {
            AudioQueueBufferRef b;
            if (AudioQueueAllocateBuffer(device->queue, Bytes, &b) != noErr)
                return dispose(device) ? 1 : 2;
            if (!capture) {
                memset(b->mAudioData, 0, Bytes);
                b->mAudioDataByteSize = Bytes;
            }
            if (AudioQueueEnqueueBuffer(device->queue, b, 0, NULL) != noErr)
                return dispose(device) ? 1 : 2;
        }
        *handle = CFBridgingRetain(device);
        return 0;
    }
}

bool damson_queue_start(CFTypeRef handle) {
    DamsonAudio *device = (__bridge DamsonAudio *)handle;
    return AudioQueueStart(device->queue, NULL) == noErr;
}

int damson_queue_take(CFTypeRef handle, int16_t *samples, size_t capacity) {
    DamsonAudio *device = (__bridge DamsonAudio *)handle;
    if (device->current || capacity < Samples) return -1;
    if (dispatch_semaphore_wait(device->ready, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_MSEC)))
        return 0;
    dispatch_sync(device->serial, ^{
        device->current = device->buffers[device->first];
        device->first = (device->first + 1) % Buffers;
        device->count--;
    });
    AudioQueueBufferRef b = device->current;
    UInt32 size = device->capture ? b->mAudioDataByteSize : Bytes;
    if (!size || size > Bytes || size > b->mAudioDataBytesCapacity || size % 2) return -1;
    if (device->capture) memcpy(samples, b->mAudioData, size);
    return (int)(size / 2);
}

bool damson_queue_return(CFTypeRef handle, const int16_t *samples, size_t count) {
    DamsonAudio *device = (__bridge DamsonAudio *)handle;
    AudioQueueBufferRef b = device->current;
    if (!b || count > Samples) return false;
    if (!device->capture) {
        memcpy(b->mAudioData, samples, count * sizeof(*samples));
        b->mAudioDataByteSize = (UInt32)(count * sizeof(*samples));
    }
    device->current = NULL;
    return AudioQueueEnqueueBuffer(device->queue, b, 0, NULL) == noErr;
}

bool damson_queue_close(CFTypeRef handle) {
    @autoreleasepool {
        DamsonAudio *device = CFBridgingRelease(handle);
        return dispose(device);
    }
}

// A returned buffer is reusable before all its frames reach the output.
// Keep the scheduled ranges separately to exclude silence during an underrun.
enum { ClipRanges = 12 };
typedef struct {
    double start;
    UInt32 frames;
} ClipRange;

@interface DamsonClipQueue : DamsonAudio {
@public
    UInt32 channels;
    ClipRange ranges[ClipRanges];
    unsigned rangeFirst, rangeCount;
}
@end
@implementation DamsonClipQueue
@end

CFTypeRef damson_clip_open(UInt32 rate, UInt32 channels) {
    @autoreleasepool {
        if (rate < 22050 || rate > 48000 || (channels != 1 && channels != 2)) return NULL;
        DamsonClipQueue *d = [DamsonClipQueue new];
        d->channels = channels;
        d->serial = dispatch_queue_create("damson.video.audio", DISPATCH_QUEUE_SERIAL);
        d->ready = dispatch_semaphore_create(0);
        AudioStreamBasicDescription format = {
            .mSampleRate = rate,
            .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kLinearPCMFormatFlagIsSignedInteger | kLinearPCMFormatFlagIsPacked,
            .mBytesPerPacket = 2 * channels,
            .mFramesPerPacket = 1,
            .mBytesPerFrame = 2 * channels,
            .mChannelsPerFrame = channels,
            .mBitsPerChannel = 16,
        };
        OSStatus result = AudioQueueNewOutputWithDispatchQueue(&d->queue, &format, 0,
            d->serial, ^(AudioQueueRef q, AudioQueueBufferRef b) {
                (void)q;
                [d received:b];
            });
        if (result != noErr) return NULL;
        for (int i = 0; i < Buffers; ++i) {
            AudioQueueBufferRef b;
            UInt32 size = ((rate + 99) / 100) * format.mBytesPerFrame;
            if (AudioQueueAllocateBuffer(d->queue, size, &b) != noErr) {
                dispose(d);
                return NULL;
            }
            [d received:b];
        }
        return CFBridgingRetain(d);
    }
}

bool damson_clip_mute(CFTypeRef handle, bool muted) {
    DamsonClipQueue *d = (__bridge DamsonClipQueue *)handle;
    return AudioQueueSetParameter(d->queue, kAudioQueueParam_Volume, muted ? 0 : 1) == noErr;
}

bool damson_clip_pause(CFTypeRef handle, bool paused) {
    DamsonClipQueue *d = (__bridge DamsonClipQueue *)handle;
    return (paused ? AudioQueuePause(d->queue) : AudioQueueStart(d->queue, NULL)) == noErr;
}

UInt32 damson_clip_pending(CFTypeRef handle) {
    DamsonClipQueue *d = (__bridge DamsonClipQueue *)handle;
    if (!d->rangeCount) return 0;
    AudioTimeStamp at = {0};
    double now = -INFINITY;
    if (AudioQueueGetCurrentTime(d->queue, NULL, &at, NULL) == noErr &&
        (at.mFlags & kAudioTimeStampSampleTimeValid) && isfinite(at.mSampleTime))
        now = at.mSampleTime;
    UInt32 left = 0;
    while (d->rangeCount) {
        ClipRange r = d->ranges[d->rangeFirst];
        if (now < r.start + r.frames) break;
        d->rangeFirst = (d->rangeFirst + 1) % ClipRanges;
        d->rangeCount--;
    }
    for (unsigned i = 0; i < d->rangeCount; ++i) {
        ClipRange r = d->ranges[(d->rangeFirst + i) % ClipRanges];
        left += r.frames - (UInt32)fmin(r.frames, fmax(0, now - r.start));
    }
    return left;
}

int damson_clip_write(CFTypeRef handle, const int16_t *pcm, size_t count) {
    DamsonClipQueue *d = (__bridge DamsonClipQueue *)handle;
    if (!count || count > 960 || count % d->channels) return -1;
    if (d->rangeCount == ClipRanges ||
        dispatch_semaphore_wait(d->ready, DISPATCH_TIME_NOW)) return 0;
    __block AudioQueueBufferRef b;
    dispatch_sync(d->serial, ^{
        b = d->buffers[d->first];
        d->first = (d->first + 1) % Buffers;
        d->count--;
    });
    UInt32 bytes = (UInt32)count * sizeof(*pcm);
    if (bytes > b->mAudioDataBytesCapacity) bytes = b->mAudioDataBytesCapacity;
    if (!bytes || bytes % (2 * d->channels)) return -1;
    memcpy(b->mAudioData, pcm, bytes);
    b->mAudioDataByteSize = bytes;
    AudioTimeStamp time = {0};
    if (AudioQueueEnqueueBufferWithParameters(d->queue, b, 0, NULL,
        0, 0, 0, NULL, NULL, &time) != noErr ||
        !(time.mFlags & kAudioTimeStampSampleTimeValid) || !isfinite(time.mSampleTime))
        return -1;
    unsigned next = (d->rangeFirst + d->rangeCount) % ClipRanges;
    d->ranges[next] = (ClipRange){ time.mSampleTime, bytes / (2 * d->channels) };
    d->rangeCount++;
    return (int)(bytes / sizeof(*pcm));
}
