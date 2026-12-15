#include "ble.h"

#include <stdatomic.h>
#include "esp_bt.h"
#include "esp_bt_main.h"
#include "esp_gap_ble_api.h"
#include "esp_gatts_api.h"
#include "esp_hidd.h"
#include "esp_hidd_gatts.h"
#include "esp_log.h"
#include "esp_system.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/event_groups.h"
#include "nvs_flash.h"

#define DEVICE_NAME "RustDesk BLE HID"

// The two mouse collections allow Windows to switch coordinate types without pairing again.
#define MOUSE_HEADER(id) 0x05,0x01, 0x09,0x02, 0xa1,0x01, 0x85,id, 0x09,0x01, 0xa1,0x00, \
    0x05,0x09, 0x19,0x01, 0x29,0x05, 0x15,0x00, 0x25,0x01, 0x75,0x01, 0x95,0x05, \
    0x81,0x02, 0x75,0x03, 0x95,0x01, 0x81,0x01, 0x05,0x01, 0x09,0x30, 0x09,0x31
#define WHEEL_AND_END 0x09,0x38, 0x15,0x81, 0x25,0x7f, 0x75,0x08, 0x95,0x01, 0x81,0x06, 0xc0,0xc0

static const uint8_t descriptor[] = {
    0x05,0x01, 0x09,0x06, 0xa1,0x01, 0x85,KEYBOARD,
    0x05,0x07, 0x19,0xe0, 0x29,0xe7, 0x15,0x00, 0x25,0x01,
    0x75,0x01, 0x95,0x08, 0x81,0x02, // modifiers
    0x75,0x08, 0x95,0x01, 0x81,0x01, // reserved
    0x19,0x00, 0x29,0xa4, 0x15,0x00, 0x26,0xa4,0x00,
    0x75,0x08, 0x95,0x06, 0x81,0x00, // six keyboard usages
    0x05,0x08, 0x19,0x01, 0x29,0x05, 0x15,0x00, 0x25,0x01,
    0x75,0x01, 0x95,0x05, 0x91,0x02, 0x75,0x03, 0x95,0x01, 0x91,0x01, 0xc0,
    MOUSE_HEADER(MOUSE_RELATIVE),
    0x15,0x81, 0x25,0x7f, 0x75,0x08, 0x95,0x02, 0x81,0x06, WHEEL_AND_END,
    MOUSE_HEADER(MOUSE_ABSOLUTE),
    0x15,0x00, 0x26,0xff,0x7f, 0x75,0x10, 0x95,0x02, 0x81,0x02, WHEEL_AND_END,
};

static esp_hid_raw_report_map_t map = { .data = descriptor, .len = sizeof(descriptor) };
static const esp_hid_device_config_t config = {
    .device_name = DEVICE_NAME, .manufacturer_name = "RustDesk", .version = 1,
    .report_maps = &map, .report_maps_len = 1,
};
static esp_hidd_dev_t *hid;
static esp_timer_handle_t send_timeout;
static EventGroupHandle_t startup;
enum { ADV_CONFIGURED = 1, HID_STARTED = 2 };
static atomic_uint session;
static unsigned next_session;
static esp_ble_adv_params_t adv = {
    .adv_int_min = 0x30, .adv_int_max = 0x60, .adv_type = ADV_TYPE_IND,
    .own_addr_type = BLE_ADDR_TYPE_PUBLIC, .channel_map = ADV_CHNL_ALL,
    .adv_filter_policy = ADV_FILTER_ALLOW_SCAN_ANY_CON_ANY,
};

static void advertise(void)
{
    ESP_ERROR_CHECK_WITHOUT_ABORT(esp_ble_gap_start_advertising(&adv));
}

static void gap_event(esp_gap_ble_cb_event_t event, esp_ble_gap_cb_param_t *p)
{
    switch (event) {
    case ESP_GAP_BLE_ADV_DATA_RAW_SET_COMPLETE_EVT:
        ESP_ERROR_CHECK(p->adv_data_raw_cmpl.status == ESP_BT_STATUS_SUCCESS ? ESP_OK : ESP_FAIL);
        xEventGroupSetBits(startup, ADV_CONFIGURED);
        break;
    case ESP_GAP_BLE_SEC_REQ_EVT:
        ESP_ERROR_CHECK_WITHOUT_ABORT(esp_ble_gap_security_rsp(p->ble_security.ble_req.bd_addr, true));
        break;
    case ESP_GAP_BLE_AUTH_CMPL_EVT:
        if (p->ble_security.auth_cmpl.success) {
            atomic_store(&session, ++next_session);
        } else {
            atomic_store(&session, 0);
        }
        break;
    default:
        break;
    }
}

static void hid_event(void *arg, esp_event_base_t base, int32_t event, void *data)
{
    switch (event) {
    case ESP_HIDD_START_EVENT:
        xEventGroupSetBits(startup, HID_STARTED);
        break;
    case ESP_HIDD_DISCONNECT_EVENT:
        atomic_store(&session, 0);
        advertise();
        break;
    default:
        break;
    }
}

unsigned ble_session(void)
{
    return atomic_load(&session);
}

bool ble_report(unsigned expected, uint8_t id, uint8_t *data, size_t len)
{
    if (!expected || expected != ble_session()) return false;
    // Bluedroid waits indefinitely for the GATT send callback. A lost callback
    // must not prevent the serial timeout from releasing a held key.
    ESP_ERROR_CHECK(esp_timer_start_once(send_timeout, 1500000));
    esp_err_t result = esp_hidd_dev_input_set(hid, 0, id, data, len);
    ESP_ERROR_CHECK(esp_timer_stop(send_timeout));
    return result == ESP_OK;
}

static void send_timed_out(void *arg)
{
    esp_restart();
}

void ble_init(void)
{
    ESP_ERROR_CHECK(nvs_flash_init());
    const esp_timer_create_args_t timer = { .callback = send_timed_out, .name = "hid_send" };
    ESP_ERROR_CHECK(esp_timer_create(&timer, &send_timeout));
    startup = xEventGroupCreate();
    ESP_ERROR_CHECK(startup ? ESP_OK : ESP_ERR_NO_MEM);
    esp_bt_controller_config_t controller = BT_CONTROLLER_INIT_CONFIG_DEFAULT();
    ESP_ERROR_CHECK(esp_bt_controller_init(&controller));
    ESP_ERROR_CHECK(esp_bt_controller_enable(ESP_BT_MODE_BLE));
    ESP_ERROR_CHECK(esp_bluedroid_init());
    ESP_ERROR_CHECK(esp_bluedroid_enable());
    ESP_ERROR_CHECK(esp_ble_gap_register_callback(gap_event));
    ESP_ERROR_CHECK(esp_ble_gatts_register_callback(esp_hidd_gatts_event_handler));
    esp_ble_auth_req_t auth = ESP_LE_AUTH_REQ_SC_BOND;
    esp_ble_io_cap_t io = ESP_IO_CAP_NONE;
    ESP_ERROR_CHECK(esp_ble_gap_set_security_param(ESP_BLE_SM_AUTHEN_REQ_MODE, &auth, sizeof(auth)));
    ESP_ERROR_CHECK(esp_ble_gap_set_security_param(ESP_BLE_SM_IOCAP_MODE, &io, sizeof(io)));
    ESP_ERROR_CHECK(esp_ble_gap_set_device_name(DEVICE_NAME));
    static uint8_t advertising[] = {
        2, 0x01, 0x06, 3, 0x03, 0x12, 0x18, 3, 0x19, 0xc1, 0x03,
        sizeof(DEVICE_NAME), 0x09, 'R','u','s','t','D','e','s','k',' ','B','L','E',' ','H','I','D',
    };
    ESP_ERROR_CHECK(esp_ble_gap_config_adv_data_raw(advertising, sizeof(advertising)));
    ESP_ERROR_CHECK(esp_hidd_dev_init(&config, ESP_HID_TRANSPORT_BLE, hid_event, &hid));
    xEventGroupWaitBits(startup, ADV_CONFIGURED | HID_STARTED, pdFALSE, pdTRUE, portMAX_DELAY);
    advertise();
}
