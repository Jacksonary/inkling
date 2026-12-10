"""Small fixtures shared by more than one QA test module."""

from __future__ import annotations


def compiled_profile_marker(
    profile: str = "release", opt_level: str = "3", debug: str = "false"
) -> bytes:
    """Return the build-stamped profile marker embedded in a release binary."""

    return (
        f"INKLING_COMPILED_PROFILE_V1;profile={profile};"
        f"opt_level={opt_level};debug={debug}"
    ).encode("ascii")
