// Decode single H.264 and AAC samples with the installed system frameworks.
// The caller located the samples and checked their formats. No function here
// opens a file, and AVFoundation's readers stay unused because they cache on disk.
#include <AudioToolbox/AudioToolbox.h>
#include <VideoToolbox/VideoToolbox.h>
#include <stdlib.h>

struct video {
    CMVideoFormatDescriptionRef format;
    VTDecompressionSessionRef session;
    size_t width, height;
    uint8_t *out;
    int result;
};

static bool copy(CVImageBufferRef image, const struct video *video) {
    if (CVPixelBufferGetPixelFormatType(image) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferGetWidth(image) != video->width ||
        CVPixelBufferGetHeight(image) != video->height ||
        CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly)) return false;
    const uint8_t *base = CVPixelBufferGetBaseAddress(image);
    size_t stride = CVPixelBufferGetBytesPerRow(image);
    bool complete = base && stride >= video->width * 4;
    uint8_t *to = video->out;
    for (size_t y = 0; complete && y < video->height; y++) {
        const uint8_t *from = base + y * stride;
        for (size_t x = 0; x < video->width; x++, from += 4, to += 4) {
            to[0] = from[2];
            to[1] = from[1];
            to[2] = from[0];
            to[3] = 255;
        }
    }
    CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
    return complete;
}

static void decoded(void *owner, void *frame, OSStatus status, VTDecodeInfoFlags flags,
                    CVImageBufferRef image, CMTime at, CMTime length) {
    (void)frame; (void)flags; (void)at; (void)length;
    struct video *video = owner;
    if (status) video->result = -1;
    else if (image && video->out) video->result = copy(image, video) ? 1 : -1;
}

void damson_video_close(struct video *video) {
    if (video->session) {
        VTDecompressionSessionInvalidate(video->session);
        CFRelease(video->session);
    }
    if (video->format) CFRelease(video->format);
    free(video);
}

static bool start(struct video *video, const uint8_t *const *sets, const size_t *sizes,
                  size_t count, int32_t width, int32_t height) {
    if (CMVideoFormatDescriptionCreateFromH264ParameterSets(
            NULL, count, sets, sizes, 4, &video->format)) return false;
    CMVideoDimensions size = CMVideoFormatDescriptionGetDimensions(video->format);
    if (size.width != width || size.height != height) return false;
    NSDictionary *output = @{
        (id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
        (id)kCVPixelBufferWidthKey: @(video->width),
        (id)kCVPixelBufferHeightKey: @(video->height),
    };
    VTDecompressionOutputCallbackRecord callback = {decoded, video};
    return !VTDecompressionSessionCreate(NULL, video->format, NULL,
                                         (__bridge CFDictionaryRef)output, &callback,
                                         &video->session);
}

// The system decoder scales to the output size. NULL if the parameter sets
// describe another size than the caller read from them.
struct video *damson_video_open(const uint8_t *const *sets, const size_t *sizes, size_t count,
                                int32_t width, int32_t height, int32_t to_width,
                                int32_t to_height) {
    struct video *video = calloc(1, sizeof *video);
    if (!video) return NULL;
    video->width = (size_t)to_width;
    video->height = (size_t)to_height;
    if (start(video, sets, sizes, count, width, height)) return video;
    damson_video_close(video);
    return NULL;
}

// Returns 1 after writing width * height * 4 bytes, 0 without a picture or
// without `out`, and -1 after an error. Without flags the callback runs before the call returns.
int damson_video_decode(struct video *video, const uint8_t *sample, size_t len, uint8_t *out) {
    CMBlockBufferRef block = NULL;
    CMSampleBufferRef buffer = NULL;
    video->out = out;
    video->result = 0;
    OSStatus status = CMBlockBufferCreateWithMemoryBlock(
        NULL, NULL, len, NULL, NULL, 0, len, kCMBlockBufferAssureMemoryNowFlag, &block);
    if (!status) status = CMBlockBufferReplaceDataBytes(sample, block, 0, len);
    if (!status) status = CMSampleBufferCreateReady(
        NULL, block, video->format, 1, 0, NULL, 1, &len, &buffer);
    if (!status) status = VTDecompressionSessionDecodeFrame(video->session, buffer, 0, NULL, NULL);
    if (buffer) CFRelease(buffer);
    if (block) CFRelease(block);
    video->out = NULL;
    return status ? -1 : video->result;
}

struct sound {
    AudioConverterRef converter;
    uint32_t channels;
    const uint8_t *packet;
    uint32_t len;
    AudioStreamPacketDescription description;
};

// Any other status would end the stream instead of waiting for more input.
enum { WAITING = 'wait' };

static OSStatus feed(AudioConverterRef converter, UInt32 *packets, AudioBufferList *data,
                     AudioStreamPacketDescription **description, void *owner) {
    (void)converter;
    struct sound *sound = owner;
    if (!sound->packet) {
        *packets = 0;
        return WAITING;
    }
    sound->description = (AudioStreamPacketDescription){0, 0, sound->len};
    data->mBuffers[0] = (AudioBuffer){sound->channels, sound->len, (void *)sound->packet};
    if (description) *description = &sound->description;
    sound->packet = NULL;
    *packets = 1;
    return noErr;
}

void damson_sound_close(struct sound *sound) {
    if (sound->converter) AudioConverterDispose(sound->converter);
    free(sound);
}

struct sound *damson_sound_open(const uint8_t *descriptor, uint32_t len, uint32_t rate,
                                uint32_t channels) {
    struct sound *sound = calloc(1, sizeof *sound);
    if (!sound) return NULL;
    sound->channels = channels;
    AudioStreamBasicDescription from = {
        .mSampleRate = rate, .mFormatID = kAudioFormatMPEG4AAC,
        .mFramesPerPacket = 1024, .mChannelsPerFrame = channels,
    };
    AudioStreamBasicDescription to = {
        .mSampleRate = rate, .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
        .mBytesPerPacket = 2 * channels, .mFramesPerPacket = 1, .mBytesPerFrame = 2 * channels,
        .mChannelsPerFrame = channels, .mBitsPerChannel = 16,
    };
    if (AudioConverterNew(&from, &to, &sound->converter) ||
        AudioConverterSetProperty(sound->converter, kAudioConverterDecompressionMagicCookie,
                                  len, descriptor)) {
        damson_sound_close(sound);
        return NULL;
    }
    return sound;
}

// Returns the number of frames written, at most `capacity`, or -1.
int damson_sound_decode(struct sound *sound, const uint8_t *packet, uint32_t len, int16_t *out,
                        uint32_t capacity) {
    sound->packet = packet;
    sound->len = len;
    AudioBufferList list = {1, {{sound->channels, capacity * 2 * sound->channels, out}}};
    UInt32 frames = capacity;
    OSStatus status = AudioConverterFillComplexBuffer(
        sound->converter, feed, sound, &frames, &list, NULL);
    sound->packet = NULL;
    return status && status != WAITING ? -1 : (int)frames;
}

bool damson_sound_reset(struct sound *sound) {
    return !AudioConverterReset(sound->converter);
}
