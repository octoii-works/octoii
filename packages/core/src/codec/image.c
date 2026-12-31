#include "image.h"
#include <stdlib.h>
#include <string.h>
#include "src/webp/demux.h"

#define STB_IMAGE_STATIC
#define STBI_NO_STDIO
#define STBI_NO_HDR
#define STBI_NO_LINEAR
#define STBI_ONLY_PNG
#define STBI_ONLY_JPEG
#define STBI_ONLY_GIF
#define STBI_ONLY_BMP
#define STBI_MAX_DIMENSIONS 32768
#define STBI_MALLOC(n) ((size_t)(n) <= (160u << 20) ? malloc(n) : NULL)
#define STBI_REALLOC(p,n) ((size_t)(n) <= (160u << 20) ? realloc(p,n) : NULL)
#define STBI_FREE(p) free(p)
#define STB_IMAGE_IMPLEMENTATION
#include "stb_image.h"

#define STB_IMAGE_RESIZE_STATIC
#define STB_IMAGE_RESIZE_IMPLEMENTATION
#include "stb_image_resize2.h"

#define STB_IMAGE_WRITE_STATIC
#define STBI_WRITE_NO_STDIO
#define STB_IMAGE_WRITE_IMPLEMENTATION
#include "stb_image_write.h"

// Orient the bounded preview instead of allocating a second full source raster.
// TIFF 5..8 transpose the axes before flipping the display coordinates.
void octoii_orient_rgba(const uint8_t *src, uint8_t *dst, int w, int h, int orientation) {
    const int transpose = orientation >= 5;
    const int width = transpose ? h : w;
    const int height = transpose ? w : h;
    const int flip_x = orientation == 2 || orientation == 3 || orientation == 6 || orientation == 7;
    const int flip_y = orientation == 3 || orientation == 4 || orientation == 7 || orientation == 8;
    for (int y = 0; y < h; y++) {
        for (int x = 0; x < w; x++) {
            int u = transpose ? y : x, v = transpose ? x : y;
            if (flip_x) u = width - 1 - u;
            if (flip_y) v = height - 1 - v;
            memcpy(dst + 4 * ((size_t)v * width + u), src + 4 * ((size_t)y * w + x), 4);
        }
    }
}

void octoii_free_png(uint8_t *data) { STBIW_FREE(data); }

uint8_t *octoii_fit_png(const uint8_t *data, size_t len, int webp, int width,
                        int height, int edge, int orientation, size_t limit, size_t *written) {
    WebPAnimDecoder *decoder = NULL;
    uint8_t *pixels = NULL, *png = NULL;
    int w, h;
    *written = 0;
    if (width < 1 || height < 1 || width > STBI_MAX_DIMENSIONS ||
        height > STBI_MAX_DIMENSIONS || len > INT_MAX || edge < 1) return NULL;
    if (webp) {
        if (!WebPGetInfo(data, len, &w, &h) || w != width || h != height) return NULL;
        WebPData input = {data, len};
        decoder = WebPAnimDecoderNew(&input, NULL);
        if (!decoder) return NULL;
        int timestamp;
        if (!WebPAnimDecoderGetNext(decoder, &pixels, &timestamp)) goto done;
    } else {
        if (!stbi_info_from_memory(data, (int)len, &w, &h, NULL) ||
            w != width || h != height) return NULL;
        pixels = stbi_load_from_memory(data, (int)len, &w, &h, NULL, 4);
        if (!pixels || w != width || h != height) goto done;
    }
    const int longest = width > height ? width : height;
    if (edge > longest) edge = longest;
    // Always sample the original. Halving the edge bounds the retry count.
    for (; edge > 0; edge /= 2) {
        int x = (width * edge + longest / 2) / longest;
        int y = (height * edge + longest / 2) / longest;
        if (!x) x = 1;
        if (!y) y = 1;
        const size_t bytes = (size_t)x * y * 4;
        uint8_t *out = pixels;
        if (x != width || y != height) {
            out = malloc(bytes);
            if (!out) break;
            if (!stbir_resize_uint8_srgb(pixels, width, height, 0, out, x, y, 0, STBIR_RGBA)) {
                free(out);
                break;
            }
        }
        if (orientation != 1) {
            uint8_t *oriented = malloc(bytes);
            if (oriented) octoii_orient_rgba(out, oriented, x, y, orientation);
            if (out != pixels) free(out);
            if (!oriented) break;
            out = oriented;
            if (orientation >= 5) { int temp = x; x = y; y = temp; }
        }
        int size = 0;
        png = stbi_write_png_to_mem(out, x * 4, x, y, 4, &size);
        if (out != pixels) free(out);
        if (!png) break;
        if (size > 0 && (size_t)size <= limit) {
            *written = (size_t)size;
            break;
        }
        octoii_free_png(png);
        png = NULL;
    }
done:
    if (decoder) WebPAnimDecoderDelete(decoder);
    else stbi_image_free(pixels);
    return png;
}
