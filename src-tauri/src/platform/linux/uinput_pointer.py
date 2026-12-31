#!/usr/bin/env python3
"""Absolute pointer injection via /dev/uinput (EV_ABS), no external packages.

The absolute range is mapped linearly onto the compositor's logical desktop
bounding box (from DisplayConfig), so coordinates are exact logical pixels
regardless of per-monitor scales or pointer acceleration.
"""
import ctypes
import os
import struct
import sys
import time

libc = ctypes.CDLL("libc.so.6", use_errno=True)
libc.ioctl.restype = ctypes.c_int


def iow(base, nr, size):
    return (1 << 30) | (size << 16) | (ord(base) << 8) | nr


def io(base, nr):
    return (ord(base) << 8) | nr


UI_SET_EVBIT = iow("U", 100, 4)
UI_SET_KEYBIT = iow("U", 101, 4)
UI_SET_RELBIT = iow("U", 102, 4)
UI_SET_ABSBIT = iow("U", 103, 4)
UI_DEV_CREATE = io("U", 1)
UI_DEV_DESTROY = io("U", 2)
UI_DEV_SETUP = iow("U", 3, 92)
UI_ABS_SETUP = iow("U", 4, 28)

EV_SYN, EV_KEY, EV_REL, EV_ABS = 0, 1, 2, 3
SYN_REPORT = 0
ABS_X, ABS_Y = 0, 1
REL_HWHEEL, REL_WHEEL = 6, 8
BTN_LEFT, BTN_RIGHT = 0x110, 0x111
ABS_MAX = 32767


class AbsInfo(ctypes.Structure):
    _fields_ = [
        ("value", ctypes.c_int32),
        ("minimum", ctypes.c_int32),
        ("maximum", ctypes.c_int32),
        ("fuzz", ctypes.c_int32),
        ("flat", ctypes.c_int32),
        ("resolution", ctypes.c_int32),
    ]


class AbsSetup(ctypes.Structure):
    _fields_ = [("code", ctypes.c_uint16), ("pad", ctypes.c_uint16), ("absinfo", AbsInfo)]


class Setup(ctypes.Structure):
    _fields_ = [
        ("bustype", ctypes.c_uint16),
        ("vendor", ctypes.c_uint16),
        ("product", ctypes.c_uint16),
        ("version", ctypes.c_uint16),
        ("name", ctypes.c_char * 80),
        ("ff_effects_max", ctypes.c_uint32),
    ]


class Pointer:
    def __init__(self, min_x, min_y, width, height):
        self.min_x = min_x
        self.min_y = min_y
        self.width = max(1, width)
        self.height = max(1, height)
        try:
            self.fd = os.open("/dev/uinput", os.O_WRONLY | os.O_NONBLOCK)
        except OSError as error:
            sys.stderr.write(
                f"нет доступа к /dev/uinput ({error}); пользователь должен быть в группе input\n"
            )
            sys.exit(2)
        self._ioctl(UI_SET_EVBIT, EV_ABS)
        self._ioctl(UI_SET_EVBIT, EV_KEY)
        self._ioctl(UI_SET_ABSBIT, ABS_X)
        self._ioctl(UI_SET_ABSBIT, ABS_Y)
        for button in (BTN_LEFT, BTN_RIGHT):
            self._ioctl(UI_SET_KEYBIT, button)
        setup = Setup()
        setup.bustype = 0x06  # BUS_VIRTUAL
        setup.vendor = 0x4841
        setup.product = 0x5253
        setup.version = 1
        setup.name = b"HARNESS-S virtual pointer"
        self._ioctl(UI_DEV_SETUP, ctypes.byref(setup))
        for axis in (ABS_X, ABS_Y):
            abs_setup = AbsSetup()
            abs_setup.code = axis
            abs_setup.absinfo.minimum = 0
            abs_setup.absinfo.maximum = ABS_MAX
            self._ioctl(UI_ABS_SETUP, ctypes.byref(abs_setup))
        self._ioctl(UI_DEV_CREATE, 0)
        time.sleep(0.15)

    def _ioctl(self, request, arg):
        result = libc.ioctl(self.fd, ctypes.c_ulong(request), arg)
        if result < 0:
            errno = ctypes.get_errno()
            raise OSError(errno, os.strerror(errno))

    def _emit(self, event_type, code, value):
        os.write(self.fd, struct.pack("qqHHi", 0, 0, event_type, code, value))

    def _sync(self):
        self._emit(EV_SYN, SYN_REPORT, 0)

    def move(self, x, y):
        ax = int(round(((x - self.min_x) / self.width) * ABS_MAX))
        ay = int(round(((y - self.min_y) / self.height) * ABS_MAX))
        ax = max(0, min(ABS_MAX, ax))
        ay = max(0, min(ABS_MAX, ay))
        self._emit(EV_ABS, ABS_X, ax)
        self._emit(EV_ABS, ABS_Y, ay)
        self._sync()

    def button(self, code, down):
        self._emit(EV_KEY, code, 1 if down else 0)
        self._sync()

    def scroll(self, dx, dy):
        if dx:
            self._emit(EV_REL, REL_HWHEEL, int(dx))
        if dy:
            self._emit(EV_REL, REL_WHEEL, int(dy))
        self._sync()

    def close(self):
        try:
            self._ioctl(UI_DEV_DESTROY, 0)
        finally:
            os.close(self.fd)


def main():
    args = sys.argv[1:]
    if len(args) < 5:
        sys.stderr.write(
            "использование: uinput_pointer.py <min_x> <min_y> <width> <height> <move|click|double_click|drag|scroll> ...\n"
        )
        return 2
    min_x, min_y, width, height = (float(value) for value in args[:4])
    command = args[4:]
    try:
        pointer = Pointer(min_x, min_y, int(round(width)), int(round(height)))
    except OSError as error:
        sys.stderr.write(f"uinput: {error}\n")
        return 2
    try:
        action = command[0]
        if action == "move" and len(command) >= 3:
            pointer.move(float(command[1]), float(command[2]))
            time.sleep(0.05)
        elif action in ("click", "double_click") and len(command) >= 3:
            button = BTN_RIGHT if len(command) >= 4 and command[3] == "right" else BTN_LEFT
            pointer.move(float(command[1]), float(command[2]))
            time.sleep(0.04)
            repeats = 2 if action == "double_click" else 1
            for index in range(repeats):
                pointer.button(button, True)
                time.sleep(0.03)
                pointer.button(button, False)
                if index + 1 < repeats:
                    time.sleep(0.07)
        elif action == "drag" and len(command) >= 5:
            x1, y1, x2, y2 = map(float, command[1:5])
            pointer.move(x1, y1)
            time.sleep(0.04)
            pointer.button(BTN_LEFT, True)
            time.sleep(0.05)
            steps = 8
            for step in range(1, steps + 1):
                pointer.move(x1 + (x2 - x1) * step / steps, y1 + (y2 - y1) * step / steps)
                time.sleep(0.02)
            pointer.button(BTN_LEFT, False)
        elif action == "scroll" and len(command) >= 3:
            pointer.scroll(int(float(command[1])), int(float(command[2])))
            time.sleep(0.05)
        else:
            sys.stderr.write(f"uinput_pointer: непонятная команда {' '.join(command)}\n")
            return 2
    finally:
        time.sleep(0.05)
        pointer.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
