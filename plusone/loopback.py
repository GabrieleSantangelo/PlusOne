"""v4l2loopback's devices, made and removed while Plus One runs, through the
module's control node (/dev/v4l2loopback): no module option decides how many
there are, and no program lists the webcam while the tablet is not answering
(docs/PRESENCE.md). The control node is the user's by the package's udev rule
(data/70-plus-one-v4l2loopback.rules: uaccess); without it (a Plus One from
source, an old package) usable() is false and the caller falls back to the
devices the module's options made.

The numbers and the struct are the module's (0.15.3), as its control ioctl reads
them (v4l2loopback.h: struct v4l2_loopback_config, V4L2LOOPBACK_CTL_*).
"""
import errno
import fcntl
import os
import struct
import time

CONTROL = "/dev/v4l2loopback"

# _IOW('~', 1, struct v4l2_loopback_config) and _IOW('~', 2, int), _IOWR('~', 3, struct ...). ADD
# answers the new device's number (the ioctl's return value); REMOVE takes the number as its argument
# itself, not a pointer to it, and answers EBUSY while any program has the device open.
CTL_ADD = 0x40487E01
CTL_REMOVE = 0x40047E02
CTL_QUERY = 0xC0487E03

# struct v4l2_loopback_config { __s32 output_nr; __s32 unused; char card_label[32];
#   __u32 min_width, max_width, min_height, max_height; __s32 max_buffers, max_openers, debug,
#   announce_all_caps; }: 72 bytes, the size the ioctl numbers carry.
CONFIG = struct.Struct("=ii32sIIIIiiii")
assert CONFIG.size == 72
LABEL_MAX = 31  # card_label's bytes, one for its end

MAX_BUFFERS = 2    # as the writer's queue: nothing is kept for a slow reader
MAX_OPENERS = 64   # the writer, programs, and the ones that only look (PipeWire, a camera list)
MIN_SIZE = (2, 1)  # the module's own limits: what the tablet's picture is turned into is the writer's
MAX_SIZE = (8192, 8192)


class Unsupported(OSError):
    """The module has no such control: an older v4l2loopback than 0.15 (Debian's and Ubuntu's dkms
    package is 0.12.x), whose control ioctls have other numbers and no config struct. The control node
    answers ENOTTY, or EINVAL for a request of a size it does not know. Nothing can be made through it:
    the devices its options made are what there is (a static one: packaging/debian/postinst)."""


def config(label, exclusive_caps=True, number=-1):
    """The bytes of a config for CTL_ADD: card_label label, announce_all_caps 0 (the device says
    it is a camera only once something writes to it, as Chrome and Discord need: exclusive_caps),
    number -1 (the next free one)."""
    name = label.encode()
    if len(name) > LABEL_MAX:
        raise ValueError(f"the card label is longer than {LABEL_MAX} bytes")
    return CONFIG.pack(number, 0, name, MIN_SIZE[0], MAX_SIZE[0], MIN_SIZE[1], MAX_SIZE[1], MAX_BUFFERS,
                       MAX_OPENERS, 0, 0 if exclusive_caps else 1)


def number_of(path):
    """N of /dev/videoN, or None."""
    name = os.path.basename(path)
    return int(name[5:]) if name.startswith("video") and name[5:].isdigit() else None


class Loopback:
    """The control node. ioctl and the node's path are the tests' to replace."""

    def __init__(self, control=CONTROL, ioctl=fcntl.ioctl):
        self.control, self._ioctl = control, ioctl

    def usable(self):
        """Whether this user may use the control node (the package's udev rule: uaccess)."""
        return os.access(self.control, os.R_OK | os.W_OK)

    def _call(self, request, argument):
        fd = os.open(self.control, os.O_RDWR | os.O_CLOEXEC)
        try:
            return self._ioctl(fd, request, argument)
        finally:
            os.close(fd)

    def add(self, label, exclusive_caps=True):
        """A new device, its number: OSError if the module says no; Unsupported if it is too old to
        be asked (ENOTTY, EINVAL)."""
        # A buffer that can change, or ioctl gives the bytes back and not the number.
        try:
            return self._call(CTL_ADD, bytearray(config(label, exclusive_caps)))
        except OSError as e:
            if e.errno in (errno.ENOTTY, errno.EINVAL):
                raise Unsupported(e.errno, "v4l2loopback is older than 0.15") from e
            raise

    def remove(self, number):
        """The device gone; OSError(EBUSY) while any program has the device open, ENODEV if there is none;
        Unsupported on a module too old to be asked (ENOTTY)."""
        try:
            self._call(CTL_REMOVE, number)
        except OSError as e:
            if e.errno == errno.ENOTTY:
                raise Unsupported(e.errno, "v4l2loopback is older than 0.15") from e
            raise

    def query(self, number):
        """(card label, announces all caps) of that device, or None if there is none."""
        buffer = bytearray(config("", number=number))
        try:
            self._call(CTL_QUERY, buffer)
        except OSError as e:
            if e.errno in (errno.ENODEV, errno.EINVAL):
                return None
            raise
        fields = CONFIG.unpack(bytes(buffer))
        return fields[2].split(b"\0", 1)[0].decode(errors="replace"), bool(fields[-1])


def wait_for_node(path, timeout=1.5, step=0.01):
    """Whether this user may write to path (/dev/videoN) within timeout seconds: udev makes the
    node, and gives the user its access (uaccess), a moment after the module made the device."""
    deadline = time.monotonic() + timeout
    while True:
        if os.access(path, os.W_OK):
            return True
        if time.monotonic() >= deadline:
            return False
        time.sleep(step)
