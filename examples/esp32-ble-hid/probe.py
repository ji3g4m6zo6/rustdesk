"""Exercise the paired board from Windows. Requires pyserial (included in ESP-IDF)."""

import argparse
from contextlib import contextmanager
import struct
import sys
import time

import serial
from serial.tools import list_ports


def exchange(port, command):
    port.write((command + "\n").encode("ascii"))
    deadline = time.monotonic() + 1
    while time.monotonic() < deadline:
        line = port.readline().strip()
        if line.startswith(b"RDH1 "):
            return line[5:].decode("ascii")
    raise TimeoutError("No RDH1 reply. Check the COM port and installed firmware.")


def send(port, command):
    reply = exchange(port, command)
    if reply != "OK":
        raise RuntimeError(f"{command.split()[0]}: {reply}")


@contextmanager
def bridge(port_name):
    with serial.Serial(port=None, baudrate=115200, timeout=0.1, write_timeout=1) as port:
        # DevKit auto-programming circuits connect DTR/RTS to reset and boot.
        port.dtr = port.rts = False
        port.port = port_name
        port.open()
        # Some USB-UART drivers reset the board when the port is opened.
        for attempt in range(6):
            try:
                state = exchange(port, "STATUS")
                break
            except TimeoutError:
                if attempt == 5:
                    raise
        yield port, state


def key(port, usage, modifiers=0):
    send(port, "K " + bytes([modifiers, 0, usage, 0, 0, 0, 0, 0]).hex())


def point(port, x, y, buttons=0):
    send(port, "A " + struct.pack("<BHHb", buttons, x, y, 0).hex())


def move(port, dx, dy, buttons=0, wheel=0):
    send(port, "R " + struct.pack("<Bbbb", buttons, dx, dy, wheel).hex())


def bounded(low, high):
    def parse(value):
        number = int(value, 0)
        if not low <= number <= high:
            raise argparse.ArgumentTypeError(f"expected {low}..{high}")
        return number
    return parse


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", help="Windows COM port")
    parser.add_argument("--delay", type=bounded(0, 60), default=3,
                        help="seconds to focus the target before sending input (default 3)")
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("ports")
    commands.add_parser("status")
    tap = commands.add_parser("tap", help="press and release a keyboard HID usage, e.g. 0x04 for A")
    tap.add_argument("usage", type=bounded(4, 0xa4))
    tap.add_argument("--modifiers", type=bounded(0, 255), default=0,
                     help="HID modifier bits, e.g. 2 for left Shift")
    tap.add_argument("--hold-ms", type=bounded(1, 10000), default=80)
    for name, coords in (("point", ("x", "y")), ("click", ("x", "y")),
                         ("drag", ("x", "y", "to_x", "to_y"))):
        sub = commands.add_parser(name)
        for coord in coords:
            sub.add_argument(coord, type=bounded(0, 32767))
    rel = commands.add_parser("move", help="send a relative mouse displacement")
    rel.add_argument("dx", type=bounded(-127, 127))
    rel.add_argument("dy", type=bounded(-127, 127))
    scroll = commands.add_parser("wheel")
    scroll.add_argument("steps", type=bounded(-127, 127))
    commands.add_parser("switch", help="absolute, relative, absolute in one serial session")
    args = parser.parse_args()
    if args.action == "ports":
        for port in list_ports.comports():
            print(f"{port.device}  {port.description}")
        return
    if not args.port:
        parser.error("--port is required for this command")
    with bridge(args.port) as (port, state):
        if args.action == "status":
            print(f"RDH1 {state}")
            return
        if state != "READY":
            raise RuntimeError(f"Board reports {state}. Pair it in Windows or close the active session.")
        print(f"Focus the target window. Input starts in {args.delay} seconds.", flush=True)
        time.sleep(args.delay)
        send(port, "BEGIN")
        try:
            if args.action == "tap":
                key(port, args.usage, args.modifiers)
                remaining = args.hold_ms
                while remaining > 400:
                    time.sleep(0.4)
                    send(port, "PING")
                    remaining -= 400
                time.sleep(remaining / 1000)
                key(port, 0)
            elif args.action in ("point", "click", "drag"):
                point(port, args.x, args.y)
                if args.action != "point":
                    point(port, args.x, args.y, 1)
                    time.sleep(0.1)
                    if args.action == "drag":
                        for i in range(1, 13):
                            point(port, args.x + (args.to_x - args.x) * i // 12,
                                  args.y + (args.to_y - args.y) * i // 12, 1)
                            time.sleep(0.025)
                    point(port, getattr(args, "to_x", args.x), getattr(args, "to_y", args.y))
            elif args.action == "move":
                move(port, args.dx, args.dy)
            elif args.action == "wheel":
                move(port, 0, 0, wheel=args.steps)
            elif args.action == "switch":
                point(port, 8192, 8192)
                time.sleep(0.3)
                for _ in range(12):
                    move(port, 8, 0)
                    time.sleep(0.025)
                time.sleep(0.3)
                point(port, 16384, 16384)
        finally:
            send(port, "END")
        print("Board accepted the reports. Verify the result in the target window.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError) as error:
        sys.exit(str(error))
