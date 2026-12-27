// ScreenCaptureKit delivers samples on a private serial queue. Only the
// system picker may grant a display or window to this call.
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <ImageIO/ImageIO.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <math.h>

enum { Choosing, Selected, Canceled, Failed };
enum { MaxWidth = 640, MaxHeight = 480, Block = 320, AudioCap = Block * 3 };

// Returns the best quality within the target size, or else the smallest result
// within the limit.
static NSData *cast_jpeg(CGImageRef image, size_t target, size_t limit) {
    NSData *smallest = nil;
    for (NSNumber *quality in @[@0.84, @0.63, @0.40, @0.22]) {
        NSMutableData *data = [NSMutableData data];
        CGImageDestinationRef dst = CGImageDestinationCreateWithData(
            (__bridge CFMutableDataRef)data, CFSTR("public.jpeg"), 1, NULL);
        if (!dst) return nil;
        NSDictionary *options = @{(__bridge NSString *)kCGImageDestinationLossyCompressionQuality:quality};
        CGImageDestinationAddImage(dst, image, (__bridge CFDictionaryRef)options);
        bool ok = CGImageDestinationFinalize(dst);
        CFRelease(dst);
        if (!ok || !data.length) return nil;
        if (data.length <= limit) smallest = data;
        if (data.length <= target) break;
    }
    return smallest;
}

// Half the size loses more detail than a low quality, but always fits.
static NSData *cast_half(CGImageRef image, CGColorSpaceRef space, size_t target, size_t limit) {
    size_t w = MAX(1, CGImageGetWidth(image) / 2), h = MAX(1, CGImageGetHeight(image) / 2);
    CGContextRef context = CGBitmapContextCreate(
        NULL, w, h, 8, 0, space, kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst);
    if (!context) return nil;
    CGContextSetInterpolationQuality(context, kCGInterpolationHigh);
    CGContextDrawImage(context, CGRectMake(0, 0, w, h), image);
    CGImageRef half = CGBitmapContextCreateImage(context);
    CGContextRelease(context);
    NSData *encoded = half ? cast_jpeg(half, target, limit) : nil;
    if (half) CGImageRelease(half);
    return encoded;
}

// The mapped buffer stays locked until ImageIO finishes reading every row.
static NSData *encode(CVPixelBufferRef buffer, size_t target, size_t limit) {
    if (!buffer || CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA)
        return nil;
    size_t w = CVPixelBufferGetWidth(buffer), h = CVPixelBufferGetHeight(buffer);
    size_t stride = CVPixelBufferGetBytesPerRow(buffer);
    if (!w || !h || w > MaxWidth || h > MaxHeight || stride < w * 4 ||
        stride > 16384 || CVPixelBufferGetDataSize(buffer) < stride * h)
        return nil;
    if (CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess)
        return nil;
    void *base = CVPixelBufferGetBaseAddress(buffer);
    CGDataProviderRef data = base ? CGDataProviderCreateWithData(NULL, base, stride * h, NULL) : NULL;
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGImageRef image = data && space ?
        CGImageCreate(w, h, 8, 32, stride, space,
                      kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst,
                      data, NULL, false, kCGRenderingIntentDefault) : NULL;
    NSData *encoded = image ? cast_jpeg(image, target, limit) : nil;
    if (image && !encoded) encoded = cast_half(image, space, target, limit);
    if (image) CGImageRelease(image);
    if (space) CGColorSpaceRelease(space);
    if (data) CGDataProviderRelease(data);
    CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    return encoded;
}

API_AVAILABLE(macos(14.0))
@interface DamsonCast : NSObject <SCContentSharingPickerObserver, SCStreamOutput, SCStreamDelegate> {
    SCContentFilter *_source;
    SCStream *_stream;
    dispatch_queue_t _samples;
    NSData *_picture;
    int16_t _audio[AudioCap];
    size_t _count;
    int _status;
    BOOL _sound;
    BOOL _closed;
    BOOL _switching;
    size_t _limit;
    size_t _target;
}
- (void)choose:(BOOL)sound limit:(size_t)limit;
- (void)watch:(BOOL)watch;
- (void)setTarget:(size_t)bytes;
- (void)finish:(int)status;
- (int)status;
- (size_t)copyImage:(uint8_t *)dst capacity:(size_t)n;
- (BOOL)copySound:(int16_t *)dst;
@end

@implementation DamsonCast

- (void)choose:(BOOL)sound limit:(size_t)limit {
    @synchronized(self) {
        if (_closed) return;
        _limit = limit;
        _sound = sound;
        _samples = dispatch_queue_create("org.damson.screen", DISPATCH_QUEUE_SERIAL);
    }
    SCContentSharingPicker *picker = SCContentSharingPicker.sharedPicker;
    SCContentSharingPickerConfiguration *config = [SCContentSharingPickerConfiguration new];
    config.allowedPickerModes = SCContentSharingPickerModeSingleDisplay |
                                SCContentSharingPickerModeSingleWindow;
    config.allowsChangingSelectedContent = NO;
    picker.defaultConfiguration = config;
    [picker addObserver:self];
    picker.active = YES;
    [picker present];
}

- (void)contentSharingPicker:(SCContentSharingPicker *)picker
         didUpdateWithFilter:(SCContentFilter *)filter forStream:(SCStream *)stream {
    @synchronized(self) {
        if (_closed || stream || _status != Choosing || !filter) return;
        _source = filter;
        _status = Selected;
    }
}

- (void)contentSharingPicker:(SCContentSharingPicker *)picker didCancelForStream:(SCStream *)stream {
    [self finish:Canceled];
}

- (void)contentSharingPickerStartDidFailWithError:(NSError *)error {
    [self finish:Failed];
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    [self failStream:stream];
}

- (void)failStream:(SCStream *)stream {
    @synchronized(self) {
        if (!stream || _stream != stream) return;
        [self finish:Failed];
    }
}

- (SCStream *)detach {
    SCStream *old = _stream;
    _stream = nil;
    _picture = nil;
    _count = 0;
    memset(_audio, 0, sizeof(_audio));
    return old;
}

- (void)finish:(int)status {
    SCStream *old;
    @synchronized(self) {
        if (_closed) return;
        _closed = YES;
        _status = status;
        _source = nil;
        old = [self detach];
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        SCContentSharingPicker *picker = SCContentSharingPicker.sharedPicker;
        [picker removeObserver:self];
        picker.active = NO;
        [old stopCaptureWithCompletionHandler:nil];
    });
}

- (void)watch:(BOOL)watch {
    @synchronized(self) { _switching = YES; }
    dispatch_async(dispatch_get_main_queue(), ^{ [self applyWatch:watch]; });
}

- (void)setTarget:(size_t)bytes {
    @synchronized(self) { _target = bytes; }
}

- (void)applyWatch:(BOOL)watch {
    @synchronized(self) {
        if (_closed || !_source) return;
        _switching = NO;
        if (watch == (_stream != nil)) return;
        if (!watch) {
            SCStream *old = [self detach];
            [old stopCaptureWithCompletionHandler:nil];
            return;
        }
        CGSize size = _source.contentRect.size;
        if (!isfinite(size.width) || !isfinite(size.height) || size.width < 1 || size.height < 1 ||
            size.width > 65536 || size.height > 65536) {
            [self finish:Failed];
            return;
        }
        double scale = fmin(MaxWidth / size.width, MaxHeight / size.height);
        SCStreamConfiguration *config = [SCStreamConfiguration new];
        config.width = MAX(2, (size_t)floor(size.width * scale) & ~(size_t)1);
        config.height = MAX(2, (size_t)floor(size.height * scale) & ~(size_t)1);
        config.minimumFrameInterval = CMTimeMake(1, 6);
        config.scalesToFit = YES;
        config.pixelFormat = kCVPixelFormatType_32BGRA;
        config.queueDepth = 3;
        config.capturesAudio = _sound;
        config.excludesCurrentProcessAudio = YES;
        config.sampleRate = 16000;
        config.channelCount = 1;
        if (@available(macOS 15.0, *)) config.captureMicrophone = NO;
        SCStream *stream = [[SCStream alloc] initWithFilter:_source configuration:config delegate:self];
        if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:_samples error:NULL] ||
            (_sound && ![stream addStreamOutput:self type:SCStreamOutputTypeAudio sampleHandlerQueue:_samples error:NULL])) {
            [self finish:Failed];
            return;
        }
        _stream = stream;
        __weak SCStream *weakStream = stream;
        [stream startCaptureWithCompletionHandler:^(NSError *error) {
            if (error) [self failStream:weakStream];
        }];
    }
}

- (void)sound:(CMSampleBufferRef)sample from:(SCStream *)stream {
    CMAudioFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    const AudioStreamBasicDescription *spec = format ? CMAudioFormatDescriptionGetStreamBasicDescription(format) : NULL;
    if (!spec || spec->mFormatID != kAudioFormatLinearPCM || !(spec->mFormatFlags & kAudioFormatFlagIsFloat)
        || (spec->mFormatFlags & kAudioFormatFlagIsBigEndian) || spec->mBitsPerChannel != 32
        || spec->mChannelsPerFrame != 1 || spec->mBytesPerFrame != sizeof(float)
        || spec->mSampleRate != 16000) {
        [self failStream:stream];
        return;
    }
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    size_t length = block ? CMBlockBufferGetDataLength(block) : 0;
    if (length == 0 || length % sizeof(float)) return;
    size_t count = MIN(length / sizeof(float), AudioCap);
    float samples[AudioCap];
    if (CMBlockBufferCopyDataBytes(block, length - count * sizeof(float), count * sizeof(float), samples))
        return;
    @synchronized(self) {
        if (_stream != stream || !_sound) return;
        size_t keep = MIN(_count, AudioCap - count);
        memmove(_audio, _audio + (_count - keep), keep * sizeof(int16_t));
        _count = keep;
        for (size_t i = 0; i < count; ++i) {
            float s = isfinite(samples[i]) ? samples[i] : 0;
            _audio[_count++] = (int16_t)lrintf(fminf(1, fmaxf(-1, s)) * 32767);
        }
    }
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    @autoreleasepool {
        if (!CMSampleBufferIsValid(sample) || !CMSampleBufferDataIsReady(sample)) return;
        if (type == SCStreamOutputTypeAudio) {
            [self sound:sample from:stream];
            return;
        }
        if (type != SCStreamOutputTypeScreen) return;
        NSArray *items = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
        NSNumber *status = items.firstObject[SCStreamFrameInfoStatus];
        if (!status || status.integerValue != SCFrameStatusComplete) {
            if (status && (status.integerValue == SCFrameStatusBlank ||
                           status.integerValue == SCFrameStatusStopped ||
                           status.integerValue == SCFrameStatusSuspended))
                [self failStream:stream];
            return;
        }
        size_t target, limit;
        @synchronized(self) {
            target = _target;
            limit = _limit;
        }
        NSData *bytes = encode(CMSampleBufferGetImageBuffer(sample), target, limit);
        @synchronized(self) {
            if (stream != _stream) return;
            if (!bytes) [self finish:Failed];
            else _picture = bytes;
        }
    }
}

- (int)status {
    @synchronized(self) { return _status; }
}

- (size_t)copyImage:(uint8_t *)dst capacity:(size_t)n {
    @synchronized(self) {
        size_t len = _picture.length;
        if (_switching || !len || len > n) return 0;
        [_picture getBytes:dst length:len];
        _picture = nil;
        return len;
    }
}

- (BOOL)copySound:(int16_t *)dst {
    @synchronized(self) {
        if (_switching || _count < Block) return NO;
        memcpy(dst, _audio, Block * sizeof(int16_t));
        _count -= Block;
        memmove(_audio, _audio + Block, _count * sizeof(int16_t));
        return YES;
    }
}
@end

void *damson_pick_screen(int sound, size_t limit) {
    if (@available(macOS 14.0, *)) {
        DamsonCast *session = [DamsonCast new];
        dispatch_async(dispatch_get_main_queue(), ^{ [session choose:sound != 0 limit:limit]; });
        return (__bridge_retained void *)session;
    }
    return NULL;
}

int damson_screen_status(void *handle) {
    if (@available(macOS 14.0, *)) return [(__bridge DamsonCast *)handle status];
    return Failed;
}

void damson_screen_watch(void *handle, int watch) {
    if (@available(macOS 14.0, *)) {
        DamsonCast *session = (__bridge DamsonCast *)handle;
        [session watch:watch != 0];
    }
}

void damson_screen_target(void *handle, size_t bytes) {
    if (@available(macOS 14.0, *)) [(__bridge DamsonCast *)handle setTarget:bytes];
}

size_t damson_screen_image(void *handle, uint8_t *bytes, size_t capacity) {
    if (@available(macOS 14.0, *)) return [(__bridge DamsonCast *)handle copyImage:bytes capacity:capacity];
    return 0;
}

int damson_screen_audio(void *handle, int16_t *samples) {
    if (@available(macOS 14.0, *)) return [(__bridge DamsonCast *)handle copySound:samples];
    return 0;
}

void damson_stop_screen(void *handle) {
    if (@available(macOS 14.0, *)) {
        @autoreleasepool {
            DamsonCast *session = (__bridge_transfer DamsonCast *)handle;
            [session finish:Canceled];
        }
    }
}
