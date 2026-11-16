#import "GeneratedPluginRegistrant.h"

#import "bridge_generated.h"

typedef void (*IosRgbaCallback)(uintptr_t display,
                                const uint8_t *buffer,
                                uintptr_t len,
                                uintptr_t width,
                                uintptr_t height,
                                uintptr_t stride);

void rustdesk_register_ios_rgba_callback(IosRgbaCallback cb);

