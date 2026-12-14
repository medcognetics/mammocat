"""Tests for mammocat validation bindings."""

from pathlib import Path
from struct import pack
from typing import Any, cast
from zipfile import ZIP_DEFLATED, ZIP_STORED, ZipFile, ZipInfo
from zlib import crc32

import pydicom
import pytest

from mammocat import FilterConfig, PreferenceOrder, validate_dicom, validate_directory

from .conftest import create_mammogram_dicom

VALIDATION_ROWS = 8
VALIDATION_COLUMNS = 8
BYTES_PER_PIXEL = 2


def create_validation_dicom(
    path: Path,
    *,
    laterality: str = "L",
    view_position: str = "MLO",
    include_pixel_data: bool = True,
    samples_per_pixel: int = 1,
    photometric_interpretation: str = "MONOCHROME2",
    lossy_compression: bool = False,
    modality: str = "MG",
) -> Path:
    """Create a small mammography DICOM for validation tests."""
    ds = create_mammogram_dicom(
        mammogram_type="FFDM",
        laterality=laterality,
        view_position=view_position,
        rows=VALIDATION_ROWS,
        columns=VALIDATION_COLUMNS,
    )
    ds.Modality = modality
    ds.PresentationIntentType = "FOR PRESENTATION"
    ds.SamplesPerPixel = samples_per_pixel
    ds.PhotometricInterpretation = photometric_interpretation
    if samples_per_pixel > 1:
        ds.PlanarConfiguration = 0
    if lossy_compression:
        ds.LossyImageCompression = "01"
        ds.LossyImageCompressionMethod = "ISO_10918_1"
    if include_pixel_data:
        pixel_bytes = VALIDATION_ROWS * VALIDATION_COLUMNS * BYTES_PER_PIXEL * samples_per_pixel
        ds.PixelData = b"\0" * pixel_bytes
    ds.save_as(path, enforce_file_format=True)
    return path


@pytest.fixture(params=[Path, str])
def validation_dicom(request: pytest.FixtureRequest, tmp_path: Path) -> Path | str:
    path = create_validation_dicom(tmp_path / "valid.dcm")
    return request.param(path)


def test_validate_dicom_selection_report_passes(validation_dicom: Path | str) -> None:
    report = validate_dicom(validation_dicom)
    file_report = report["files"][0]

    assert report["status"] == "pass"
    assert report["summary"]["valid"] is True
    assert report["summary"]["profile"] == "selection"
    assert report["summary"]["source_type"] == "file"
    assert file_report["pixel"]["pixel_data_present"] is True
    assert file_report["mammography"]["view_modifiers"] == []
    assert file_report["mammography"]["conventional_orientation"]["status"] == "matches"
    assert file_report["selection"]["eligible"] is True


def test_orientation_findings_warn_or_inform_without_invalidating(tmp_path: Path) -> None:
    requires_flip_path = create_validation_dicom(
        tmp_path / "requires-flip.dcm", laterality="R", view_position="CC"
    )
    requires_flip_ds = pydicom.dcmread(requires_flip_path)
    requires_flip_ds.PatientOrientation = ["A", "R"]
    requires_flip_ds.save_as(requires_flip_path, enforce_file_format=True)

    indeterminate_path = create_validation_dicom(tmp_path / "indeterminate.dcm")
    indeterminate_ds = pydicom.dcmread(indeterminate_path)
    del indeterminate_ds.PatientOrientation
    indeterminate_ds.save_as(indeterminate_path, enforce_file_format=True)

    not_applicable_path = create_validation_dicom(
        tmp_path / "not-applicable.dcm", laterality="L", view_position="ML"
    )

    cases = [
        (requires_flip_path, "requires_flip", "conventional_orientation_requires_flip", "warnings"),
        (indeterminate_path, "indeterminate", "conventional_orientation_indeterminate", "warnings"),
        (
            not_applicable_path,
            "not_applicable",
            "conventional_orientation_not_applicable",
            "info",
        ),
    ]
    for path, status, code, message_group in cases:
        report = validate_dicom(path)
        file_report = report["files"][0]
        assert report["status"] == "pass"
        assert file_report["mammography"]["conventional_orientation"]["status"] == status
        assert code in {message["code"] for message in file_report[message_group]}


def test_validate_dicom_selection_failure_returns_report(tmp_path: Path) -> None:
    path = create_validation_dicom(tmp_path / "missing-pixel-data.dcm", include_pixel_data=False)

    report = validate_dicom(path)

    assert report["status"] == "fail"
    assert report["summary"]["valid"] is False
    assert any(error["code"] == "missing_pixel_data" for error in report["files"][0]["errors"])


def test_validate_dicom_extraction_profile_allows_missing_pixel_data(tmp_path: Path) -> None:
    path = create_validation_dicom(tmp_path / "metadata-only.dcm", include_pixel_data=False)

    report = validate_dicom(path, profile="extraction")

    assert report["status"] == "pass"
    assert report["summary"]["profile"] == "extraction"
    assert any(
        warning["code"] == "missing_pixel_data" for warning in report["files"][0]["warnings"]
    )


def test_validate_dicom_warns_for_rgb_without_failing(tmp_path: Path) -> None:
    path = create_validation_dicom(
        tmp_path / "rgb.dcm",
        samples_per_pixel=3,
        photometric_interpretation="RGB",
    )

    report = validate_dicom(path)
    warning_codes = {warning["code"] for warning in report["files"][0]["warnings"]}

    assert report["status"] == "pass"
    assert "unexpected_samples_per_pixel" in warning_codes
    assert "unexpected_photometric_interpretation" in warning_codes


def test_validate_dicom_warns_for_lossy_compression_without_failing(
    tmp_path: Path,
) -> None:
    path = create_validation_dicom(tmp_path / "lossy.dcm", lossy_compression=True)

    report = validate_dicom(path)
    warning_codes = {warning["code"] for warning in report["files"][0]["warnings"]}

    assert report["status"] == "pass"
    assert "lossy_compression" in warning_codes


def test_validate_dicom_rejects_invalid_profile(validation_dicom: Path | str) -> None:
    with pytest.raises(ValueError, match="Invalid validation profile"):
        validate_dicom(validation_dicom, profile=cast(Any, "bad"))


def test_validate_dicom_missing_path_raises(tmp_path: Path) -> None:
    with pytest.raises(FileNotFoundError, match="File not found"):
        validate_dicom(tmp_path / "missing.dcm")


def test_validate_directory_reports_standard_view_coverage(tmp_path: Path) -> None:
    for laterality, view_position in [("L", "MLO"), ("R", "MLO"), ("L", "CC"), ("R", "CC")]:
        create_validation_dicom(
            tmp_path / f"{laterality.lower()}_{view_position.lower()}.dcm",
            laterality=laterality,
            view_position=view_position,
        )

    report = validate_directory(tmp_path)

    assert report["status"] == "pass"
    assert report["summary"]["file_count"] == 4
    assert report["directory"]["missing_views"] == []
    assert all(view["selected"] for view in report["directory"]["selected_views"].values())


@pytest.mark.parametrize(
    ("compression", "folder"), [(ZIP_STORED, "nested"), (ZIP_DEFLATED, "étude")]
)
def test_validate_directory_accepts_zip_archive(
    tmp_path: Path, compression: int, folder: str
) -> None:
    dicom_paths = []
    for laterality, view_position in [("L", "MLO"), ("R", "MLO"), ("L", "CC"), ("R", "CC")]:
        dicom_paths.append(
            create_validation_dicom(
                tmp_path / f"{laterality.lower()}_{view_position.lower()}.dcm",
                laterality=laterality,
                view_position=view_position,
            )
        )
    zip_path = tmp_path / "dicoms.zip"
    with ZipFile(zip_path, "w", compression=compression) as archive:
        for dicom_path in dicom_paths:
            archive.write(dicom_path, arcname=f"{folder}/{dicom_path.name}")
        archive.writestr("notes.txt", "not a dicom")

    report = validate_directory(zip_path)

    assert report["status"] == "pass"
    assert report["summary"]["source_type"] == "zip"
    assert report["summary"]["file_count"] == 4
    assert report["directory"]["missing_views"] == []
    assert all(f"dicoms.zip::{folder}/" in file["file"]["path"] for file in report["files"])


def test_zip_preserves_distinct_unicode_path_overrides(tmp_path: Path) -> None:
    zip_path = tmp_path / "views.zip"
    with ZipFile(zip_path, "w") as archive:
        for name, side in [("a.dcm", "L"), ("b.dcm", "R")]:
            entry = ZipInfo(name)
            # Info-ZIP Unicode Path fields refer to the final legacy header name.
            path = f"{side}.dcm".encode()
            entry.extra = pack("<HHBI", 0x7075, 5 + len(path), 1, crc32(b"a.dcm")) + path
            archive.writestr(
                entry, create_validation_dicom(tmp_path / name, laterality=side).read_bytes()
            )
    zip_path.write_bytes(zip_path.read_bytes().replace(b"b.dcm", b"a.dcm"))
    report = validate_directory(zip_path)
    assert [file["file"]["path"].split("::")[-1] for file in report["files"]] == ["L.dcm", "R.dcm"]


def test_zip_rejects_invalid_declared_utf8(tmp_path: Path) -> None:
    zip_path = tmp_path / "views.zip"
    with ZipFile(zip_path, "w") as archive:
        archive.write(create_validation_dicom(tmp_path / "view.dcm"), "é.dcm")
    zip_path.write_bytes(zip_path.read_bytes().replace("é.dcm".encode(), b"\xffx.dcm"))
    with pytest.raises(RuntimeError, match="invalid UTF-8 ZIP entry name"):
        validate_directory(zip_path)


def test_zip_rejects_duplicate_raw_names_with_different_encoding_flags(tmp_path: Path) -> None:
    zip_path = tmp_path / "views.zip"
    with ZipFile(zip_path, "w") as archive:
        for name, side in [("xx.dcm", "L"), ("é.dcm", "R")]:
            archive.write(create_validation_dicom(tmp_path / name, laterality=side), name)

    # Give both entries the same raw name while only the second has the UTF-8 flag.
    zip_path.write_bytes(zip_path.read_bytes().replace(b"xx.dcm", "é.dcm".encode()))
    with pytest.raises(RuntimeError, match="duplicate ZIP entry name"):
        validate_directory(zip_path)


def test_zip_rejects_colliding_decoded_dicom_paths(tmp_path: Path) -> None:
    zip_path = tmp_path / "views.zip"
    with ZipFile(zip_path, "w") as archive:
        for name, side in [("xx.dcm", "L"), ("y.dcm", "R")]:
            archive.write(create_validation_dicom(tmp_path / name, laterality=side), name)

    # Keep the UTF-8 flag clear in both headers. ZIP 9 decodes both names as é.dcm.
    data = zip_path.read_bytes()
    zip_path.write_bytes(data.replace(b"xx.dcm", b"\xc3\xa9.dcm").replace(b"y.dcm", b"\x82.dcm"))
    with pytest.raises(RuntimeError, match="ambiguous DICOM entry path"):
        validate_directory(zip_path)


def test_validate_directory_accepts_filter_and_preference(tmp_path: Path) -> None:
    create_validation_dicom(tmp_path / "l_mlo.dcm", laterality="L", view_position="MLO")

    report = validate_directory(
        tmp_path,
        profile="extraction",
        filter_config=FilterConfig.permissive(),
        preference_order=PreferenceOrder.TOMO_FIRST,
    )

    assert report["summary"]["profile"] == "extraction"
    assert report["summary"]["file_count"] == 1


def test_validate_directory_allows_non_mg_when_filter_allows(tmp_path: Path) -> None:
    for laterality, view_position in [("L", "MLO"), ("R", "MLO"), ("L", "CC"), ("R", "CC")]:
        create_validation_dicom(
            tmp_path / f"{laterality.lower()}_{view_position.lower()}.dcm",
            laterality=laterality,
            view_position=view_position,
            modality="CT",
        )

    report = validate_directory(
        tmp_path,
        filter_config=FilterConfig(exclude_non_mg_modality=False),
    )

    assert report["status"] == "pass"
    assert report["directory"]["missing_views"] == []
    assert all(
        "non_mg_modality" not in {error["code"] for error in file["errors"]}
        for file in report["files"]
    )
    assert all(
        "non_mg_modality" in {warning["code"] for warning in file["warnings"]}
        for file in report["files"]
    )
