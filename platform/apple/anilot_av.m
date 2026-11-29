// Нативный видеовывод для macOS / iOS: AVPlayer + AVPlayerItemVideoOutput.
// Rust (src/player/apple.rs) получает BGRA→RGBA кадры и показывает их внутри окна Slint.

#import <Foundation/Foundation.h>
#import <AVFoundation/AVFoundation.h>
#import <CoreVideo/CoreVideo.h>
#import <QuartzCore/QuartzCore.h>
#include <math.h>
#if TARGET_OS_IOS
#import <UIKit/UIKit.h>
#else
#import <AppKit/AppKit.h>
#endif
#include <stdint.h>
#include <string.h>

@interface AniLotAV : NSObject
@property(nonatomic, strong) AVPlayer *player;
@property(nonatomic, strong) AVPlayerItemVideoOutput *output;
@property(nonatomic, copy) NSString *last_error;
@property(nonatomic) float rate;
@property(nonatomic) BOOL wants_play;
@end

@implementation AniLotAV
- (instancetype)init {
    self = [super init];
    _player = [AVPlayer new];
    _player.automaticallyWaitsToMinimizeStalling = YES;
    _rate = 1.0f;
    _last_error = @"";
#if TARGET_OS_IOS
    [[AVAudioSession sharedInstance] setCategory:AVAudioSessionCategoryPlayback error:nil];
    [[AVAudioSession sharedInstance] setActive:YES error:nil];
#endif
    return self;
}
@end

void *anilot_av_create(void) {
    return (__bridge_retained void *)[AniLotAV new];
}

void anilot_av_destroy(void *p) {
    if (!p) return;
    AniLotAV *av = (__bridge_transfer AniLotAV *)p;
    [av.player pause];
    [av.player replaceCurrentItemWithPlayerItem:nil];
}

// headers: строки "Key: Value\n" (Referer, User-Agent и т.д.)
int anilot_av_load(void *p, const char *url, const char *headers, double start) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    av.last_error = @"";
    NSString *s = [NSString stringWithUTF8String:url ?: ""];
    NSURL *u = [s hasPrefix:@"/"] ? [NSURL fileURLWithPath:s] : [NSURL URLWithString:s];
    if (!u) { av.last_error = @"некорректная ссылка"; return 1; }

    NSMutableDictionary *hdr = [NSMutableDictionary new];
    NSString *h = headers ? [NSString stringWithUTF8String:headers] : @"";
    for (NSString *line in [h componentsSeparatedByString:@"\n"]) {
        NSRange r = [line rangeOfString:@": "];
        if (r.location == NSNotFound) continue;
        hdr[[line substringToIndex:r.location]] = [line substringFromIndex:r.location + 2];
    }
    NSDictionary *options = hdr.count ? @{@"AVURLAssetHTTPHeaderFieldsKey": hdr} : nil;
    AVURLAsset *asset = [AVURLAsset URLAssetWithURL:u options:options];
    AVPlayerItem *item = [AVPlayerItem playerItemWithAsset:asset];
    NSDictionary *attrs = @{(id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA)};
    av.output = [[AVPlayerItemVideoOutput alloc] initWithPixelBufferAttributes:attrs];
    [item addOutput:av.output];
    [av.player replaceCurrentItemWithPlayerItem:item];
    if (start > 0.5) {
        [av.player seekToTime:CMTimeMakeWithSeconds(start, 600) toleranceBefore:kCMTimeZero toleranceAfter:kCMTimeZero];
    }
    av.wants_play = YES;
    av.player.rate = av.rate;
    return 0;
}

void anilot_av_play(void *p) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    av.wants_play = YES;
    av.player.rate = av.rate;
}

void anilot_av_pause(void *p) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    av.wants_play = NO;
    [av.player pause];
}

void anilot_av_seek(void *p, double secs) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    [av.player seekToTime:CMTimeMakeWithSeconds(secs, 600) toleranceBefore:kCMTimeZero toleranceAfter:kCMTimeZero];
}

void anilot_av_set_rate(void *p, double rate) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    av.rate = (float)rate;
    if (av.wants_play) av.player.rate = av.rate;
}

void anilot_av_set_volume(void *p, double volume) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    av.player.volume = (float)volume;
}

void anilot_av_stop(void *p) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    [av.player pause];
    [av.player replaceCurrentItemWithPlayerItem:nil];
    av.output = nil;
}

void anilot_av_state(void *p, double *pos, double *dur, int *paused, int *buffering, int *ended, int *failed) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    AVPlayerItem *item = av.player.currentItem;
    double t = item ? CMTimeGetSeconds(item.currentTime) : 0;
    double d = item ? CMTimeGetSeconds(item.duration) : 0;
    *pos = isfinite(t) ? t : 0;
    *dur = isfinite(d) ? d : 0;
    *paused = !av.wants_play;
    *buffering = item && av.wants_play && av.player.timeControlStatus == AVPlayerTimeControlStatusWaitingToPlayAtSpecifiedRate;
    *ended = (*dur > 0 && *pos >= *dur - 0.3 && av.player.rate == 0 && av.wants_play);
    *failed = 0;
    if (item && item.status == AVPlayerItemStatusFailed) {
        *failed = 1;
        av.last_error = item.error.localizedDescription ?: @"ошибка воспроизведения";
    }
}

const char *anilot_av_error(void *p) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    return av.last_error.UTF8String;
}

// Возвращает 1, если скопирован новый кадр. Кадр уменьшается целым шагом, чтобы влезть в max_w × max_h.
int anilot_av_copy_frame(void *p, uint8_t *dst, int cap_len, int max_w, int max_h, int *out_w, int *out_h) {
    AniLotAV *av = (__bridge AniLotAV *)p;
    if (!av.output) return 0;
    CMTime t = [av.output itemTimeForHostTime:CACurrentMediaTime()];
    if (![av.output hasNewPixelBufferForItemTime:t]) return 0;
    CVPixelBufferRef pb = [av.output copyPixelBufferForItemTime:t itemTimeForDisplay:NULL];
    if (!pb) return 0;
    CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    size_t w = CVPixelBufferGetWidth(pb), h = CVPixelBufferGetHeight(pb);
    size_t stride = CVPixelBufferGetBytesPerRow(pb);
    const uint8_t *src = (const uint8_t *)CVPixelBufferGetBaseAddress(pb);
    size_t step = 1;
    while (w / step > (size_t)max_w || h / step > (size_t)max_h) step++;
    size_t ow = w / step, oh = h / step;
    int ok = 0;
    if (src && ow * oh * 4 <= (size_t)cap_len) {
        for (size_t y = 0; y < oh; y++) {
            const uint8_t *row = src + (y * step) * stride;
            uint8_t *o = dst + y * ow * 4;
            for (size_t x = 0; x < ow; x++) {
                const uint8_t *px = row + (x * step) * 4; // BGRA
                o[0] = px[2]; o[1] = px[1]; o[2] = px[0]; o[3] = 255;
                o += 4;
            }
        }
        *out_w = (int)ow; *out_h = (int)oh;
        ok = 1;
    }
    CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    CFRelease(pb);
    return ok;
}

int anilot_open_url(const char *url) {
    NSURL *u = [NSURL URLWithString:[NSString stringWithUTF8String:url ?: ""]];
    if (!u) return 0;
#if TARGET_OS_IOS
    dispatch_async(dispatch_get_main_queue(), ^{
        [[UIApplication sharedApplication] openURL:u options:@{} completionHandler:nil];
    });
    return 1;
#else
    return [[NSWorkspace sharedWorkspace] openURL:u] ? 1 : 0;
#endif
}
