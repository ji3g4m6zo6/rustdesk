#include <stdio.h>
#include <string.h>
#include "driver/uart.h"
#include "esp_system.h"
#include "esp_timer.h"
#include "ble.h"

static unsigned owner;
static int64_t last_command;
static bool key_held;
static uint8_t held_mouse;
static uint8_t release_pointer[ABSOLUTE_SIZE];
static const uint8_t sizes[] = {0, KEYBOARD_SIZE, RELATIVE_SIZE, ABSOLUTE_SIZE};

static bool release_mouse(void)
{
    if (held_mouse && !ble_report(owner, held_mouse, release_pointer, sizes[held_mouse])) {
        return false;
    }
    held_mouse = 0;
    return true;
}

static bool end_session(void)
{
    if (owner && owner == ble_session()) {
        uint8_t released[KEYBOARD_SIZE] = {0};
        if (key_held && !ble_report(owner, KEYBOARD, released, sizeof(released))) {
            return false;
        }
        key_held = false;
        if (!release_mouse()) {
            return false;
        }
    }
    key_held = false;
    held_mouse = 0;
    owner = 0;
    return true;
}

static int hex_digit(char ch)
{
    if (ch >= '0' && ch <= '9') return ch - '0';
    if (ch >= 'a' && ch <= 'f') return ch - 'a' + 10;
    if (ch >= 'A' && ch <= 'F') return ch - 'A' + 10;
    return -1;
}

static const char *handle_command(const char *line)
{
    unsigned connection = ble_session();
    if (!strcmp(line, "STATUS")) {
        return !connection ? "DISCONNECTED" : owner ? "ACTIVE" : "READY";
    }
    if (!strcmp(line, "BEGIN")) {
        if (!connection) return "DISCONNECTED";
        if (owner) return "BUSY";
        owner = connection;
        last_command = esp_timer_get_time();
        return "OK";
    }
    if (!owner || owner != connection) return "INACTIVE";
    if (!strcmp(line, "END")) return end_session() ? "OK" : "SEND_ERROR";
    if (!strcmp(line, "PING")) {
        last_command = esp_timer_get_time();
        return "OK";
    }
    uint8_t id;
    switch (line[0]) {
    case 'K': id = KEYBOARD; break;
    case 'R': id = MOUSE_RELATIVE; break;
    case 'A': id = MOUSE_ABSOLUTE; break;
    default: return "BAD_REPORT";
    }
    size_t size = sizes[id];
    if (strlen(line) != 2 + size * 2 || line[1] != ' ') return "BAD_REPORT";
    uint8_t data[KEYBOARD_SIZE];
    for (size_t i = 0; i < size; ++i) {
        int hi = hex_digit(line[2 + 2 * i]);
        int lo = hex_digit(line[3 + 2 * i]);
        if (hi < 0 || lo < 0) return "BAD_REPORT";
        data[i] = (hi << 4) | lo;
    }
    if (id == KEYBOARD) {
        if (data[1] != 0) return "BAD_REPORT";
        for (size_t i = 2; i < size; ++i) {
            if (data[i] > 0xa4) return "BAD_REPORT";
        }
    } else {
        if (data[0] > 31 || data[size - 1] == 0x80) return "BAD_REPORT";
        if (id == MOUSE_ABSOLUTE && ((data[2] | data[4]) & 0x80)) return "BAD_REPORT";
        if (id == MOUSE_RELATIVE && (data[1] == 0x80 || data[2] == 0x80)) return "BAD_REPORT";
        if (held_mouse && held_mouse != id && !release_mouse()) return "SEND_ERROR";
    }
    if (!ble_report(owner, id, data, size)) return "SEND_ERROR";
    if (id == KEYBOARD) {
        const uint8_t released[KEYBOARD_SIZE] = {0};
        key_held = memcmp(data, released, size) != 0;
    } else {
        held_mouse = data[0] ? id : 0;
        memset(release_pointer, 0, sizeof(release_pointer));
        if (id == MOUSE_ABSOLUTE) memcpy(release_pointer + 1, data + 1, 4);
    }
    last_command = esp_timer_get_time();
    return "OK";
}

void app_main(void)
{
    ble_init();
    ESP_ERROR_CHECK(uart_driver_install(UART_NUM_0, 2048, 0, 0, NULL, 0));
    char line[32];
    size_t used = 0;
    bool discard = false;
    for (;;) {
        uint8_t ch;
        int count = uart_read_bytes(UART_NUM_0, &ch, 1, pdMS_TO_TICKS(50));
        if (owner && (owner != ble_session() || esp_timer_get_time() - last_command > 1500000)) {
            if (!end_session()) {
                esp_restart(); // Dropping the HID connection also releases held keys on the host.
            }
        }
        if (count == 0) continue;
        ESP_ERROR_CHECK(count == 1 ? ESP_OK : ESP_FAIL);
        if (ch == '\n') {
            line[used] = 0;
            printf("RDH1 %s\n", discard ? "BAD_REPORT" : handle_command(line));
            fflush(stdout);
            used = 0;
            discard = false;
        } else if (ch != '\r') {
            if (used >= sizeof(line) - 1 || ch < 32 || ch > 126) discard = true;
            if (!discard) line[used++] = (char)ch;
        }
    }
}
