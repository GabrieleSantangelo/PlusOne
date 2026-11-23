"""v4l2loopback's control node: the bytes of the module's struct and ioctl numbers (no real /dev/v4l2loopback)."""
import errno
import fcntl
import struct

import pytest

from plusone import loopback


def _ioc(direction, kind, number, size):
    """The kernel's _IOC(dir, type, nr, size), written out (asm-generic/ioctl.h)."""
    return (direction << 30) | (size << 16) | (ord(kind) << 8) | number


def test_the_ioctl_numbers_are_the_modules():
    # _IOW('~', 1, struct v4l2_loopback_config), _IOW('~', 2, int), _IOWR('~', 3, struct ...): read from the
    # module's own control ioctl (0.15.3), the struct being 72 bytes.
    assert loopback.CTL_ADD == _ioc(1, "~", 1, 72) == 0x40487E01
    assert loopback.CTL_REMOVE == _ioc(1, "~", 2, 4) == 0x40047E02
    assert loopback.CTL_QUERY == _ioc(3, "~", 3, 72) == 0xC0487E03
    assert loopback.CONFIG.size == 72


def test_the_config_bytes_are_the_structs_layout():
    data = loopback.config("Plus One tablet camera")
    label = b"Plus One tablet camera".ljust(32, b"\0")
    # output_nr -1 (the next free), unused 0, card_label[32], min_width, max_width, min_height, max_height,
    # max_buffers 2, max_openers 64, debug 0, announce_all_caps 0 (exclusive_caps: Chrome and Discord need it).
    expected = (struct.pack("<i", -1) + struct.pack("<i", 0) + label
                + struct.pack("<IIII", 2, 8192, 1, 8192) + struct.pack("<iiii", 2, 64, 0, 0))
    assert data == expected and len(data) == 72
    assert data[8:40].startswith(b"Plus One tablet camera\0")
    assert struct.unpack_from("<i", data, 68)[0] == 0  # announce_all_caps, the last field
    assert struct.unpack_from("<i", loopback.config("x", exclusive_caps=False), 68)[0] == 1


def test_a_label_that_does_not_fit_is_refused():
    loopback.config("x" * 31)
    with pytest.raises(ValueError):
        loopback.config("x" * 32)  # the module keeps 31 bytes and the end


def test_the_device_number_of_a_path():
    assert loopback.number_of("/dev/video12") == 12
    assert loopback.number_of("/dev/video") is None and loopback.number_of("/dev/sda1") is None


class FakeModule:
    """The module's side of the control node."""

    def __init__(self, first=7):
        self.devices = {}
        self.next = first
        self.open = {}  # number -> programs that have it open
        self.calls = []

    def ioctl(self, fd, request, argument):
        self.calls.append((request, bytes(argument) if isinstance(argument, bytearray) else argument))
        if request == loopback.CTL_ADD:
            fields = loopback.CONFIG.unpack(bytes(argument))
            number, self.next = self.next, self.next + 1
            self.devices[number] = fields
            return number
        if request == loopback.CTL_REMOVE:
            if argument not in self.devices:
                raise OSError(errno.ENODEV, "no such device")
            if self.open.get(argument):
                raise OSError(errno.EBUSY, "busy")
            del self.devices[argument]
            return 0
        if request == loopback.CTL_QUERY:
            number = loopback.CONFIG.unpack(bytes(argument))[0]
            if number not in self.devices:
                raise OSError(errno.ENODEV, "no such device")
            argument[:] = loopback.CONFIG.pack(number, 0, self.devices[number][2], *self.devices[number][3:])
            return 0
        raise OSError(errno.ENOTTY, "not a control ioctl")


@pytest.fixture
def control(tmp_path):
    node = tmp_path / "v4l2loopback"
    node.write_bytes(b"")
    module = FakeModule()
    return loopback.Loopback(str(node), ioctl=module.ioctl), module


def test_adding_a_device_answers_its_number(control):
    camera, module = control
    assert camera.add("Plus One tablet camera") == 7
    request, sent = module.calls[0]
    assert request == loopback.CTL_ADD and sent == loopback.config("Plus One tablet camera")
    assert camera.add("Plus One tablet camera") == 8  # the next free one: the module's pick


def test_removing_a_device(control):
    camera, module = control
    number = camera.add("Plus One tablet camera")
    camera.remove(number)
    assert module.calls[-1] == (loopback.CTL_REMOVE, number)  # the number itself, not a pointer to it
    assert module.devices == {}
    with pytest.raises(OSError) as error:
        camera.remove(number)
    assert error.value.errno == errno.ENODEV


def test_a_device_a_program_has_open_is_not_removed(control):
    camera, module = control
    number = camera.add("Plus One tablet camera")
    module.open[number] = 1
    with pytest.raises(OSError) as error:
        camera.remove(number)
    assert error.value.errno == errno.EBUSY and number in module.devices
    module.open[number] = 0
    camera.remove(number)
    assert module.devices == {}


def test_a_device_is_queried_by_its_number(control):
    camera, _module = control
    number = camera.add("Plus One tablet camera")
    assert camera.query(number) == ("Plus One tablet camera", False)
    assert camera.query(99) is None


def test_the_control_node_is_usable_when_this_user_may_open_it(tmp_path):
    assert not loopback.Loopback(str(tmp_path / "missing")).usable()
    node = tmp_path / "v4l2loopback"
    node.write_bytes(b"")
    node.chmod(0o000)
    try:
        import os
        if os.geteuid() != 0:
            assert not loopback.Loopback(str(node)).usable()
    finally:
        node.chmod(0o600)
    assert loopback.Loopback(str(node)).usable()


def test_the_real_ioctl_hands_back_the_number_through_a_buffer_that_can_change():
    # What add() relies on: fcntl.ioctl with a bytearray answers the ioctl's own return value
    # (with bytes it answers the buffer, and the number is lost). Tried on a pipe's FIONREAD.
    import os
    import termios
    read, write = os.pipe()
    try:
        os.write(write, b"abc")
        assert fcntl.ioctl(read, termios.FIONREAD, bytearray(4)) == 0  # the return value, 0: not the 3 in the buffer
    finally:
        os.close(read)
        os.close(write)


def test_waiting_for_the_node(tmp_path, monkeypatch):
    node = tmp_path / "video9"
    assert not loopback.wait_for_node(str(node), timeout=0.05)
    node.write_bytes(b"")
    assert loopback.wait_for_node(str(node), timeout=0.05)


@pytest.mark.parametrize("code", [errno.ENOTTY, errno.EINVAL])
def test_an_old_module_cannot_be_asked_to_make_a_device(tmp_path, code):
    # v4l2loopback 0.12.x (Debian's, Ubuntu's): other ioctl numbers, no config struct.
    node = tmp_path / "v4l2loopback"
    node.write_bytes(b"")

    def old(fd, request, argument):
        raise OSError(code, "old module")
    camera = loopback.Loopback(str(node), ioctl=old)
    with pytest.raises(loopback.Unsupported):
        camera.add("Plus One tablet camera")
    assert issubclass(loopback.Unsupported, OSError)


def test_an_old_module_cannot_remove_through_the_control_either(tmp_path):
    node = tmp_path / "v4l2loopback"
    node.write_bytes(b"")

    def old(fd, request, argument):
        raise OSError(errno.ENOTTY, "old module")
    with pytest.raises(loopback.Unsupported):
        loopback.Loopback(str(node), ioctl=old).remove(3)


def test_other_errors_of_the_module_stay_what_they_are(tmp_path):
    node = tmp_path / "v4l2loopback"
    node.write_bytes(b"")

    def full(fd, request, argument):
        raise OSError(errno.ENOMEM, "no memory")
    with pytest.raises(OSError) as error:
        loopback.Loopback(str(node), ioctl=full).add("x")
    assert error.value.errno == errno.ENOMEM and not isinstance(error.value, loopback.Unsupported)
