#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>

// 非公開の型とは実行時にだけ接続する。Swift 側からは主スレッドで呼ぶ。
@protocol DMDescriptor <NSObject>
@property(copy) NSString *name;
@property uint32_t vendorID, productID, serialNum, maxPixelsWide, maxPixelsHigh;
@property CGSize sizeInMillimeters;
@property(strong) dispatch_queue_t queue;
- (void)setDispatchQueue:(dispatch_queue_t)queue;
@end
@protocol DMSettings
@property uint32_t hiDPI;
@property(copy) NSArray *modes;
@end
@protocol DMMode
- (instancetype)initWithWidth:(NSUInteger)width height:(NSUInteger)height refreshRate:(double)rate;
@end
@protocol DMDisplay
- (instancetype)initWithDescriptor:(id)descriptor;
- (BOOL)applySettings:(id)settings;
- (CGDirectDisplayID)displayID;
@end

static id<DMDisplay> active;
int32_t DMAvailable(void) {
    return NSClassFromString(@"CGVirtualDisplayDescriptor") &&
        NSClassFromString(@"CGVirtualDisplaySettings") &&
        [NSClassFromString(@"CGVirtualDisplay") instancesRespondToSelector:@selector(initWithDescriptor:)] &&
        [NSClassFromString(@"CGVirtualDisplayMode") instancesRespondToSelector:@selector(initWithWidth:height:refreshRate:)];
}
void DMRemove(void) { active = nil; }

uint32_t DMCreate(uint32_t width, uint32_t height, uint32_t scale) {
    if (!DMAvailable()) return 0;
    @try {
        id<DMDescriptor> d = [NSClassFromString(@"CGVirtualDisplayDescriptor") new];
        d.name = @"Deskmote";
        d.vendorID = 0x444d;
        d.productID = 1;
        d.serialNum = arc4random_uniform(UINT32_MAX - 1) + 1;
        d.maxPixelsWide = width * scale;
        d.maxPixelsHigh = height * scale;
        // 小さすぎる寸法（約 93×102 mm で確認）では、作れても有効にならない
        double k = fmax(1, 200 / (MIN(width, height) * 25.4 / 110));
        d.sizeInMillimeters = CGSizeMake(width * 25.4 / 110 * k, height * 25.4 / 110 * k);
        if ([d respondsToSelector:@selector(setDispatchQueue:)]) {
            [d setDispatchQueue:dispatch_get_main_queue()];
        } else if ([d respondsToSelector:@selector(setQueue:)]) {
            d.queue = dispatch_get_main_queue();
        }
        id<DMSettings> s = [NSClassFromString(@"CGVirtualDisplaySettings") new];
        s.hiDPI = scale == 2;
        id<DMMode> mode = [(id<DMMode>)[NSClassFromString(@"CGVirtualDisplayMode") alloc]
                            initWithWidth:width height:height refreshRate:120.0];
        if (!mode) return 0;
        s.modes = @[mode];
        id<DMDisplay> display = [(id<DMDisplay>)[NSClassFromString(@"CGVirtualDisplay") alloc] initWithDescriptor:d];
        if (![display applySettings:s]) return 0;
        CGDirectDisplayID number = display.displayID;
        // 有効になるまで約0.2〜0.5秒かかり、その間の CGDisplayIsMain などは当てにならない。確かめるのは Swift 側
        if (!number) return 0;
        active = display;
        return number;
    } @catch (NSException *exception) {
        return 0;
    }
}
