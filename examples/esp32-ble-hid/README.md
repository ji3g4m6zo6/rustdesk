# ESP32-WROOM-32 BLE keyboard and mouse for RustDesk

Connect the development board's USB-to-UART port to the Windows PC that will
receive the input. Pair the board with that same PC over Bluetooth. The serial
probe can test the keyboard and mouse independently of RustDesk.

## Use in a RustDesk session

Only the Windows host needs this build. Pair **RustDesk BLE HID** with
Windows and close any serial monitor. In Windows RustDesk, open **Settings →
Security → ESP32 BLE HID** and select one of the following options.

- **Off** (default) uses normal RustDesk input.
- **Auto** looks for a single connected Silicon Labs CP210x serial adapter
  and checks the firmware's `RDH1` response before sending HID reports.
- **Custom** selects a specific port such as `COM3`. Use this for other USB
  adapters or if more than one CP210x is connected.

The setting applies to authenticated remote desktop sessions with keyboard
permission on the physical Windows desktop. One session can own the port at
a time. A failed connection displays an error and uses normal RustDesk input.
After fixing a connection problem, select **Off** and then **Auto** again
or reconnect. The board releases held input when the session ends.

Connect with the standard native macOS client. In the keyboard menu, choose
**Map mode** to send physical key positions. Some clients send Caps Lock
state with letters, so Windows may only update its lock indicator when you
next press A–Z. Other keyboard modes use normal RustDesk keyboard input.

Normal pointer positioning uses the Windows primary
display. Enable **Relative mouse mode** for movement deltas and use **⌘G**
to exit that mode in the same session. The bridge supports five mouse buttons
and vertical scrolling. Select **Off** on Windows to disable the bridge.

## Build and pair

Use an ESP-IDF v5.5.6 shell in this directory. Build for the original ESP32.
Flashing replaces the board's existing application. Use the actual COM port
shown by the first command.

```powershell
python probe.py ports
idf.py set-target esp32
idf.py build
idf.py -p COM5 flash
```

In Windows Bluetooth settings, add **RustDesk BLE HID**. Close any open serial
monitor before running the probe. The ESP-IDF Python environment includes
pyserial. A standalone Python installation needs `python -m pip install pyserial`.

If using the prebuilt probe ZIP, extract it and run the following from the
extracted directory. The included flash arguments describe all three images.

```powershell
python -m pip install "esptool>=4.8,<5" pyserial
python probe.py ports
python -m esptool --chip esp32 --port COM5 write_flash "@flash_args"
```

## Check the target application

```powershell
python probe.py --port COM5 status
python probe.py --port COM5 tap 0x04
python probe.py --port COM5 tap 0x04 --modifiers 2 --hold-ms 2000
python probe.py --port COM5 point 16384 16384
python probe.py --port COM5 click 16384 16384
python probe.py --port COM5 drag 8000 8000 16000 8000
python probe.py --port COM5 move 40 0
python probe.py --port COM5 wheel 1
python probe.py --port COM5 switch
```

`status` should report `RDH1 READY`. For each input command, use the three-second
delay to focus the intended window. Try the A key in Notepad. Then repeat in
the target application. Absolute coordinates run from 0 to 32767 along each
axis. Use the primary display first. `switch` moves to the upper-left quarter,
then right in relative steps, then back to the center using absolute coordinates.
The command acknowledges the board's submission. Check the visible effect in
the application separately.

## Serial protocol

UART0, 115200 baud, 8N1. Send one ASCII command per line and read its
`RDH1 <result>` reply before sending the next command. Ignore ESP32 boot logs.

| Command | Meaning |
| --- | --- |
| `STATUS` | `READY` after BLE authentication, `ACTIVE` during a serial session, otherwise `DISCONNECTED` |
| `BEGIN` | Acquire a session on the current BLE connection |
| `K <hex>` | Eight bytes. Modifier bits, reserved zero, six keyboard usage IDs |
| `R <hex>` | Four bytes. Buttons, signed relative X, signed relative Y, signed vertical wheel |
| `A <hex>` | Six bytes. Buttons, unsigned little-endian X and Y (0..32767), signed vertical wheel |
| `PING` | Keep the session alive while idle or holding a key |
| `END` | Release held keys and mouse buttons, close the session |

Commands that change state return `OK` on success. The five low mouse button
bits are left, right, middle, back and forward. Relative axes and wheel accept
−127..127. Represent clicks with separate down and up reports. Send a heartbeat
at least every 500 ms when holding input. The board releases held input after
1.5 seconds of serial inactivity. A new BLE connection requires a new `BEGIN`.
