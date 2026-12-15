#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

enum { KEYBOARD = 1, MOUSE_RELATIVE, MOUSE_ABSOLUTE };
enum { KEYBOARD_SIZE = 8, RELATIVE_SIZE = 4, ABSOLUTE_SIZE = 6 };

void ble_init(void);
// Zero while disconnected. A replacement connection needs a fresh serial session.
unsigned ble_session(void);
bool ble_report(unsigned session, uint8_t id, uint8_t *data, size_t len);
