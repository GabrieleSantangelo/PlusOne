"""The package's maintainer scripts, as far as they can run without touching the system: the single
static webcam option of a v4l2loopback older than 0.15 (postinst, postrm), with a fake modinfo and a
file in a temporary directory instead of /etc."""
import os
import re
import shutil
import subprocess

import pytest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
POSTINST = os.path.join(ROOT, "packaging", "debian", "postinst")
POSTRM = os.path.join(ROOT, "packaging", "debian", "postrm")


def read(path):
    with open(path) as f:
        return f.read()


def test_the_scripts_parse():
    for script in (POSTINST, POSTRM):
        subprocess.run(["sh", "-n", script], check=True)


def static_text(script):
    return re.search(r"(?:camera_static_text|text)='(.*?)'\n", read(script), re.S).group(1)


def test_postinst_and_postrm_agree_on_what_was_written():
    text = static_text(POSTINST)
    assert text == static_text(POSTRM)
    assert text.splitlines()[-1] == 'options v4l2loopback devices=1 exclusive_caps=1 card_label="Plus One tablet camera"'
    assert "devices=2" not in text  # one device, never two


@pytest.fixture
def world(tmp_path):
    """A fake modinfo on PATH (says $FAKE_VERSION, or fails when it is "absent") and the function of postinst."""
    if shutil.which("dpkg") is None:
        pytest.skip("dpkg: --compare-versions")
    source = read(POSTINST)
    function = source[source.index("camera_static_conf="):source.index('if [ "$1" = "configure" ]')]
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    modinfo = bin_dir / "modinfo"
    modinfo.write_text('#!/bin/sh\n[ "$FAKE_VERSION" = absent ] && exit 1\nprintf "%s\\n" "$FAKE_VERSION"\n')
    modinfo.chmod(0o755)
    conf = tmp_path / "plus-one-camera.conf"

    def run(version, script=function + "\ncamera_static_options\necho changed=$camera_conf_changed\n"):
        environment = dict(os.environ, PATH=f"{bin_dir}:{os.environ['PATH']}", FAKE_VERSION=version,
                           CAMERA_STATIC_CONF=str(conf))
        # `set -e` as the real script has it: nothing may fail.
        done = subprocess.run(["sh", "-e", "-c", script], env=environment, capture_output=True, text=True)
        assert done.returncode == 0, done.stderr
        return done.stdout.strip()
    return run, conf, function


@pytest.mark.parametrize("version", ["0.12.5", "0.12.7-1", "0.14.99", "0.9"])
def test_an_old_module_gets_the_single_static_device(world, version):
    run, conf, _function = world
    assert run(version) == "changed=1"
    assert conf.read_text() == static_text(POSTINST) + "\n"
    options = [line for line in conf.read_text().splitlines() if not line.startswith("#")]
    assert options == ['options v4l2loopback devices=1 exclusive_caps=1 card_label="Plus One tablet camera"']
    assert run(version) == "changed="  # already there: nothing to do


@pytest.mark.parametrize("version", ["0.15.0", "0.15.3", "0.16", "1.0"])
def test_a_new_module_has_no_static_file_and_what_the_package_wrote_goes(world, version):
    run, conf, _function = world
    assert run(version) == "changed=" and not conf.exists()
    conf.write_text(static_text(POSTINST) + "\n")  # what an old module's install left
    assert run(version) == "changed=1" and not conf.exists()


def test_an_absent_module_removes_the_file_too(world):
    run, conf, _function = world
    conf.write_text(static_text(POSTINST) + "\n")
    assert run("absent") == "changed=1" and not conf.exists()
    assert run("absent") == "changed=" and not conf.exists()
    assert run("") == "changed=" and not conf.exists()  # a module that says no version: as absent


def test_a_file_the_user_wrote_is_never_touched(world):
    run, conf, _function = world
    conf.write_text("options v4l2loopback devices=3\n")
    for version in ("0.12.5", "0.15.3", "absent"):
        assert run(version) == "changed=" and conf.read_text() == "options v4l2loopback devices=3\n"


def test_an_unwritable_place_does_not_fail_the_install(world, tmp_path):
    run, conf, function = world
    environment = dict(os.environ, CAMERA_STATIC_CONF=str(tmp_path / "missing" / "dir" / "x.conf"))
    done = subprocess.run(["sh", "-e", "-c", function + "\ncamera_static_options\necho done"], env=dict(
        environment, PATH=f"{tmp_path / 'bin'}:{os.environ['PATH']}", FAKE_VERSION="0.12.5"),
        capture_output=True, text=True)
    assert done.returncode == 0 and done.stdout.strip() == "done"


def test_a_missing_modinfo_does_not_fail_the_install(world, tmp_path):
    _run, conf, function = world
    done = subprocess.run(["/bin/sh", "-e", "-c", function + "\ncamera_static_options\necho done"],
                          env=dict(os.environ, PATH="/nonexistent", CAMERA_STATIC_CONF=str(conf)),
                          capture_output=True, text=True)
    assert done.returncode == 0 and done.stdout.strip() == "done" and not conf.exists()


def postrm_part(conf):
    source = read(POSTRM)
    part = source[source.index("conf=/etc/modprobe.d/plus-one-camera.conf"):source.index("    # Likewise the webcam")]
    return part.replace("/etc/modprobe.d/plus-one-camera.conf", str(conf))


def test_postrm_removes_only_what_postinst_wrote(tmp_path):
    conf = tmp_path / "plus-one-camera.conf"
    part = postrm_part(conf)
    conf.write_text(static_text(POSTINST) + "\n")
    subprocess.run(["sh", "-e", "-c", part], check=True)
    assert not conf.exists()
    conf.write_text("options v4l2loopback devices=3\n")  # the user's
    subprocess.run(["sh", "-e", "-c", part], check=True)
    assert conf.read_text() == "options v4l2loopback devices=3\n"
    conf.unlink()
    subprocess.run(["sh", "-e", "-c", part], check=True)  # nothing there: fine


def test_the_packages_own_options_stay_dynamic():
    options = read(os.path.join(ROOT, "data", "plus-one-camera-options.conf"))
    assert "options v4l2loopback devices=0" in options
