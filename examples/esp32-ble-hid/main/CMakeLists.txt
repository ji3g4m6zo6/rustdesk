idf_component_register(SRCS "main.c" "ble.c"
                       PRIV_REQUIRES esp_hid nvs_flash esp_driver_uart esp_timer)
