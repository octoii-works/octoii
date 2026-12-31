#pragma once
#include <stddef.h>
#include <stdint.h>

// Decode the first frame and return an owned, size-limited PNG.
uint8_t *octoii_fit_png(const uint8_t *data, size_t len, int webp, int width,
                        int height, int edge, int orientation, size_t limit, size_t *written);
void octoii_free_png(uint8_t *data);

// Source and destination must be disjoint width * height * 4 byte buffers.
void octoii_orient_rgba(const uint8_t *src, uint8_t *dst, int w, int h, int orientation);
