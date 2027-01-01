// The web front end inside the program, as Rust's include_bytes! has it. The
// assembler reads crates/amber/assets when the package is built.
#include <stddef.h>
#include <stdint.h>
#include <string.h>

// Mach-O names its read-only section differently and prefixes C symbols.
#ifdef __APPLE__
#define RODATA ".section __TEXT,__const\n"
#define NAME(symbol) "_" #symbol
#else
#define RODATA ".pushsection .rodata\n"
#define NAME(symbol) #symbol
#endif
#ifdef __APPLE__
#define BACK ".text\n"
#else
#define BACK ".popsection\n"
#endif

// The path starts at include_dirs' "host".
#define ASSET(symbol, file)                                                   \
    __asm__(RODATA                                                            \
            ".global " NAME(symbol) "\n" NAME(symbol) ":\n"                    \
            ".incbin \"../../crates/amber/assets/" file "\"\n"                  \
            ".global " NAME(symbol##_end) "\n" NAME(symbol##_end) ":\n"        \
            BACK);                                                            \
    extern const uint8_t symbol[], symbol##_end[]

ASSET(amber_asset_index_html, "index.html");
ASSET(amber_asset_app_js, "app.js");
ASSET(amber_asset_style_css, "style.css");
ASSET(amber_asset_xterm_js, "xterm.js");
ASSET(amber_asset_graphemes_js, "xterm-unicode-graphemes.js");
ASSET(amber_asset_xterm_css, "xterm.css");

static const uint8_t *asset(uint32_t id, size_t *len) {
    static const uint8_t *const start[] = {amber_asset_index_html, amber_asset_app_js, amber_asset_style_css,
                                           amber_asset_xterm_js, amber_asset_graphemes_js, amber_asset_xterm_css};
    static const uint8_t *const end[] = {amber_asset_index_html_end, amber_asset_app_js_end,
                                         amber_asset_style_css_end, amber_asset_xterm_js_end,
                                         amber_asset_graphemes_js_end, amber_asset_xterm_css_end};
    if (id >= sizeof start / sizeof start[0]) {
        *len = 0;
        return NULL;
    }
    *len = (size_t)((uintptr_t)end[id] - (uintptr_t)start[id]);
    return start[id];
}

uint64_t amber_asset_size(uint32_t id) {
    size_t len;
    asset(id, &len);
    return len;
}

// Copies as much of asset `id` as `out` holds.
void amber_asset_copy(uint32_t id, uint8_t *out, size_t cap) {
    size_t len;
    const uint8_t *from = asset(id, &len);
    if (len > cap) len = cap;
    if (len != 0) memcpy(out, from, len);
}
