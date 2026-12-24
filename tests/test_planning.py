"""Tests for collection-level mammography input planning."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path
from zipfile import ZipFile

import pytest
from pydicom import Dataset, dcmread

from mammocat import (
    MammogramExtractor,
    MammogramRecord,
    plan_mammography_collection,
    validate_dicom,
    validate_directory,
)

from .conftest import (
    create_mammogram_dicom,
    create_old_format_dbt_series,
    create_old_format_dbt_slice,
)

NONSTANDARD_EXTENSION_DBT_SERIES_UID = "1.2.826.0.1.3680043.10.700.2.1"
NONSTANDARD_EXTENSION_DBT_FRAME_COUNT = 3


def _write_ffdm(path: Path) -> Path:
    ds = create_mammogram_dicom(
        mammogram_type="FFDM",
        laterality="L",
        view_position="MLO",
        study_instance_uid="1.2.826.0.1.3680043.10.700.1",
        series_instance_uid="1.2.826.0.1.3680043.10.700.1.1",
        sop_instance_uid="1.2.826.0.1.3680043.10.700.1.1.1",
    )
    ds.PresentationIntentType = "FOR PRESENTATION"
    ds.save_as(path, enforce_file_format=True)
    return path


def _write_synth(path: Path) -> Path:
    ds = create_mammogram_dicom(
        mammogram_type="SYNTH",
        laterality="L",
        view_position="MLO",
        study_instance_uid="1.2.826.0.1.3680043.10.700.1",
        series_instance_uid="1.2.826.0.1.3680043.10.700.1.2",
        sop_instance_uid="1.2.826.0.1.3680043.10.700.1.2.1",
    )
    ds.PresentationIntentType = "FOR PRESENTATION"
    ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
    ds.save_as(path, enforce_file_format=True)
    return path


def _write_old_format_dbt_series_with_suffix(directory: Path, suffix: str) -> list[Path]:
    paths = []
    for index in range(NONSTANDARD_EXTENSION_DBT_FRAME_COUNT):
        instance_number = index + 1
        path = directory / f"dbt_slice_{index}{suffix}"
        ds = create_old_format_dbt_slice(
            series_uid=NONSTANDARD_EXTENSION_DBT_SERIES_UID,
            sop_uid=f"{NONSTANDARD_EXTENSION_DBT_SERIES_UID}.{instance_number}",
            instance_number=instance_number,
        )
        ds.save_as(path, enforce_file_format=True)
        paths.append(path)
    return paths


def _run_cli(binary: str, *args: str) -> subprocess.CompletedProcess[str]:
    command = [
        "cargo",
        "run",
        "--quiet",
        "--all-features",
        "--bin",
        binary,
        "--",
        *args,
    ]
    return subprocess.run(command, check=False, capture_output=True, text=True)


def test_plan_mammography_collection_combines_2d_views_and_dbt(tmp_path: Path) -> None:
    _write_ffdm(tmp_path / "l_mlo.dcm")
    create_old_format_dbt_series(tmp_path)

    report = plan_mammography_collection(tmp_path)

    assert report["plan"] == {
        "include_2d": True,
        "include_dbt": True,
        "prefer_synthetic_2d": False,
    }
    assert report["summary"]["views_selected"] == 1
    assert report["summary"]["dbt_composition_inputs"] == 1
    selected_views = report["views"]["selected_views"].values()
    assert any(view["selected"] for view in selected_views)
    composition = report["dbt"]["composition_inputs"][0]
    assert composition["frame_count"] == 3
    assert len(composition["source_paths"]) == 3
    assert any(
        "dbt_composition_source" in role
        for source in report["source_objects"]
        for role in source["selected_as"]
    )


def test_plan_mammography_collection_recurses_into_series_directories(tmp_path: Path) -> None:
    views_dir = tmp_path / "2d"
    dbt_dir = tmp_path / "dbt"
    views_dir.mkdir()
    dbt_dir.mkdir()
    _write_ffdm(views_dir / "l_mlo.dcm")
    create_old_format_dbt_series(dbt_dir)

    report = plan_mammography_collection(tmp_path)

    assert report["summary"]["input_dicom_files"] == 4
    assert report["summary"]["mammogram_records"] == 1
    assert report["summary"]["source_objects"] == 4
    assert report["summary"]["views_selected"] == 1
    assert report["summary"]["dbt_composition_inputs"] == 1
    assert report["views"]["selected_views"]["lmlo"]["source_path"].endswith("2d/l_mlo.dcm")


def test_plan_mammography_collection_scans_readable_dbt_non_dcm_files(
    tmp_path: Path,
) -> None:
    _write_old_format_dbt_series_with_suffix(tmp_path, ".ima")

    report = plan_mammography_collection(
        tmp_path,
        include_2d=False,
        include_dbt=True,
    )

    assert report["summary"]["input_dicom_files"] == 0
    assert report["summary"]["dbt_composition_inputs"] == 1
    assert report["dbt"]["composition_inputs"][0]["frame_count"] == (
        NONSTANDARD_EXTENSION_DBT_FRAME_COUNT
    )
    assert report["dbt"]["skipped_files"] == []


def test_plan_mammography_collection_can_select_only_dbt(tmp_path: Path) -> None:
    _write_ffdm(tmp_path / "l_mlo.dcm")
    create_old_format_dbt_series(tmp_path)

    report = plan_mammography_collection(
        tmp_path,
        include_2d=False,
        include_dbt=True,
    )

    assert report["plan"] == {
        "include_2d": False,
        "include_dbt": True,
        "prefer_synthetic_2d": False,
    }
    assert report["views"] is None
    assert report["dbt"]["composition_inputs"]
    assert report["summary"]["warnings"] == 0
    assert report["warnings"] == []


def test_mammoplan_json_output(tmp_path: Path) -> None:
    _write_ffdm(tmp_path / "l_mlo.dcm")
    create_old_format_dbt_series(tmp_path)

    result = _run_cli(
        "mammoplan",
        str(tmp_path),
        "--format",
        "json",
    )

    assert result.returncode == 0, result.stderr
    report = json.loads(result.stdout)
    assert report["plan"] == {
        "include_2d": True,
        "include_dbt": True,
        "prefer_synthetic_2d": False,
    }
    assert report["summary"]["dbt_composition_inputs"] == 1


def test_mammoplan_include_flags_select_exact_input_groups(tmp_path: Path) -> None:
    _write_ffdm(tmp_path / "l_mlo.dcm")
    create_old_format_dbt_series(tmp_path)

    result = _run_cli(
        "mammoplan",
        str(tmp_path),
        "--include-dbt",
        "--format",
        "json",
    )

    assert result.returncode == 0, result.stderr
    report = json.loads(result.stdout)
    assert report["plan"] == {
        "include_2d": False,
        "include_dbt": True,
        "prefer_synthetic_2d": False,
    }
    assert report["views"] is None
    assert report["dbt"]["composition_inputs"]


def test_plan_mammography_collection_can_prefer_synthetic_2d(tmp_path: Path) -> None:
    _write_ffdm(tmp_path / "ffdm.dcm")
    _write_synth(tmp_path / "synth.dcm")

    report = plan_mammography_collection(
        tmp_path,
        include_dbt=False,
        prefer_synthetic_2d=True,
    )

    assert report["plan"] == {
        "include_2d": True,
        "include_dbt": False,
        "prefer_synthetic_2d": True,
    }
    assert report["views"]["selected_views"]["lmlo"]["source_path"].endswith("synth.dcm")


def test_mammoplan_prefer_synthetic_2d_flag(tmp_path: Path) -> None:
    _write_ffdm(tmp_path / "ffdm.dcm")
    _write_synth(tmp_path / "synth.dcm")

    result = _run_cli(
        "mammoplan",
        str(tmp_path),
        "--include-2d",
        "--prefer-synthetic-2d",
        "--format",
        "json",
    )

    assert result.returncode == 0, result.stderr
    report = json.loads(result.stdout)
    assert report["plan"] == {
        "include_2d": True,
        "include_dbt": False,
        "prefer_synthetic_2d": True,
    }
    assert report["views"]["selected_views"]["lmlo"]["source_path"].endswith("synth.dcm")


def test_mammoplan_no_longer_accepts_preference_flag(tmp_path: Path) -> None:
    _write_ffdm(tmp_path / "l_mlo.dcm")

    result = _run_cli("mammoplan", str(tmp_path), "--preference", "tomo-first")

    assert result.returncode != 0
    assert "unexpected argument '--preference'" in result.stderr


def test_mammoselect_no_longer_accepts_plan_flag(tmp_path: Path) -> None:
    _write_ffdm(tmp_path / "l_mlo.dcm")

    result = _run_cli("mammoselect", str(tmp_path), "--plan", "2d")

    assert result.returncode != 0
    assert "unexpected argument '--plan'" in result.stderr


@pytest.mark.parametrize(
    ("fields", "reason"),
    [
        ({"ImageType": ["ORIGINAL", "PRIMARY", "STEREO_SCOUT"]}, "interventional"),
        ({"ImageType": ["ORIGINAL", "PRIMARY", "TOMO_SCOUT"]}, "interventional"),
        ({"ImageType": ["ORIGINAL", "PRIMARY", "POSTFIRE_MINUS"]}, "interventional"),
        ({"ImageType": ["DERIVED", "PRIMARY", "SUBTRACTION"]}, "contrast_subtraction"),
        ({"ExposureStatus": "ABORTED"}, "failed_exposure"),
        ({"PaddleDescription": "5X5 Stereo"}, "interventional"),
        ({"Manufacturer": "KUBTEC", "ManufacturerModelName": "Xpert20"}, "specimen"),
        (
            {
                "Manufacturer": "FUJIFILM Corporation",
                "ManufacturerModelName": "FDR-3000AWS",
                "AcquisitionDeviceProcessingCode": "7307",
            },
            "specimen",
        ),
        (
            {
                "Manufacturer": "FUJIFILM Corporation",
                "ManufacturerModelName": "FDR-3000AWS",
                "AcquisitionDeviceProcessingCode": "731c",
            },
            "interventional",
        ),
        (
            {
                "Manufacturer": "GE MEDICAL SYSTEMS",
                "ManufacturerModelName": "Senographe Essential",
                "Grid": "NONE",
                "Rows": 794,
                "Columns": 990,
            },
            "interventional",
        ),
    ],
)
def test_acquisition_exclusion(tmp_path: Path, fields: dict[str, object], reason: str) -> None:
    path = _write_ffdm(tmp_path / "excluded.dcm")
    ds = dcmread(path)
    for key, value in fields.items():
        setattr(ds, key, value)
    ds.save_as(path, enforce_file_format=True)

    assert MammogramExtractor.extract_from_file(path)
    selection = validate_dicom(path)["files"][0]["selection"]
    assert reason in selection["filtered_by"]
    assert not selection["eligible"]
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0
    _write_ffdm(tmp_path / "routine.dcm")
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("paddle", ["SPOT", "MAG", "STANDARD"])
def test_keep_diagnostic_views(tmp_path: Path, paddle: str) -> None:
    path = _write_ffdm(tmp_path / "diagnostic.dcm")
    ds = dcmread(path)
    ds.PaddleDescription = paddle
    ds.Manufacturer = "FUJIFILM Corporation"
    ds.ManufacturerModelName = "FDR-4000AWS"
    ds.AcquisitionDeviceProcessingCode = "7307"
    ds.SeriesDescription = "History of biopsy"
    ds.ImageType = ["ORIGINAL", "PRIMARY", "POST_CONTRAST"]
    ds.save_as(path, enforce_file_format=True)
    assert MammogramRecord.from_file(path)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


def test_rejected_slice_blocks_whole_stack(tmp_path: Path) -> None:
    paths = create_old_format_dbt_series(tmp_path)
    ds = dcmread(paths[1])
    ds.ExposureStatus = "ABORTED"
    ds.save_as(paths[1], enforce_file_format=True)
    report = plan_mammography_collection(tmp_path, include_2d=False)
    assert report["summary"]["dbt_composition_inputs"] == 0
    assert len(report["dbt"]["skipped_files"]) == len(paths)


@pytest.mark.parametrize(
    "model",
    [
        "Senographe Essential ADS_56.10",
        "Senograph DS ADS_43.10",
        "Senographe Essential VERSION ADS_53.40",
    ],
)
def test_stereotactic_geometry_with_ads_version(tmp_path: Path, model: str) -> None:
    path = _write_ffdm(tmp_path / "scout.dcm")
    ds = dcmread(path)
    ds.Manufacturer = "GE MEDICAL SYSTEMS"
    ds.ManufacturerModelName = model
    ds.Rows, ds.Columns = 707, 989
    ds.Grid = "NONE"
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0
    ds.Grid = "FIXED"
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


def test_aborted_endpoint_missing_study_uid(tmp_path: Path) -> None:
    path = create_old_format_dbt_series(tmp_path)[-1]
    ds = dcmread(path)
    del ds.StudyInstanceUID
    ds.ExposureStatus = "ABORTED"
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_composition_inputs"] == 0


@pytest.mark.parametrize(("scheme", "code"), [("SCT", "127457009"), ("SRT", "G-8310")])
def test_coded_specimen_overrides_conventional_view(tmp_path: Path, scheme: str, code: str) -> None:
    path = _write_ffdm(tmp_path / "coded.dcm")
    ds = dcmread(path)
    item = Dataset()
    item.CodingSchemeDesignator = scheme
    item.CodeValue = code
    ds.ViewCodeSequence = [item]
    ds.save_as(path, enforce_file_format=True)
    assert "specimen" in validate_dicom(path)["files"][0]["selection"]["filtered_by"]
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize(
    "view", ["SPECIMEN", "BREAST SPECIMEN", "SPECIMEN VIEW", "LSPECIMEN", "RIGHTSPECIMEN"]
)
def test_explicit_specimen_conflicts_with_mlo(tmp_path: Path, view: str) -> None:
    path = _write_ffdm(tmp_path / "conflict.dcm")
    ds = dcmread(path)
    ds.ViewPosition = view
    item = Dataset()
    item.CodingSchemeDesignator = "SCT"
    item.CodeValue = "399368009"
    ds.ViewCodeSequence = [item]
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("sop", ["1.2.840.10008.5.1.4.1.1.13.1.3", "1.2.840.10008.5.1.4.1.1.1.2"])
@pytest.mark.parametrize("model", ["TEST_MODEL", "FDR-3000AWS"])
@pytest.mark.parametrize("last", [3, 4])
@pytest.mark.parametrize("with_position", [True, False])
def test_blocked_stack_does_not_supply_a_2d_view(
    tmp_path: Path, model: str, sop: str, last: int, with_position: bool
) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = sop
        if not with_position:
            del ds.ImagePositionPatient
        ds.InstanceNumber = [1, 2, last][index]
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.ManufacturerModelName = model
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    for dbt in (True, False):
        report = plan_mammography_collection(tmp_path, include_dbt=dbt)
        assert report["summary"]["dbt_composition_inputs"] == 0
        assert report["summary"]["views_selected"] == 0


def test_incomplete_specimen_tuple_with_conventional_view(tmp_path: Path) -> None:
    path = _write_ffdm(tmp_path / "incomplete.dcm")
    ds = dcmread(path)
    item = Dataset()
    item.CodeValue = "127457009"
    item.CodeMeaning = "tissue specimen from breast"
    ds.ViewCodeSequence = [item]
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


def test_history_alone_keeps_dbt_volume(tmp_path: Path) -> None:
    ds = create_mammogram_dicom(mammogram_type="TOMO", rows=16, columns=16)
    ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
    del ds.ViewPosition
    if "ViewCodeSequence" in ds:
        del ds.ViewCodeSequence
    ds.StudyDescription = "Follow up after specimen radiograph"
    ds.save_as(tmp_path / "volume.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_multiframe_volume_candidates"] == 1


def test_eligible_synthetic_sibling_survives_failed_exposure(tmp_path: Path) -> None:
    _write_synth(tmp_path / "routine.dcm")
    path = _write_synth(tmp_path / "failed.dcm")
    ds = dcmread(path)
    ds.ExposureStatus = "ABORTED"
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


def test_keep_conventional_sibling_despite_tomo_description(tmp_path: Path) -> None:
    for name in ("aborted", "routine"):
        path = _write_ffdm(tmp_path / f"{name}.dcm")
        ds = dcmread(path)
        ds.SeriesDescription = "Mammo with Tomo"
        ds.InstanceNumber = 1 if name == "aborted" else 2
        if name == "aborted":
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


def test_keep_structured_mip_sibling(tmp_path: Path) -> None:
    for name in ("aborted", "routine"):
        path = _write_ffdm(tmp_path / f"{name}.dcm")
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SeriesDescription = "Laplacian MIP synthetic 2D"
        ds.DerivationCodeSequence = []
        for code in ("113078", "113086"):
            item = Dataset()
            item.CodeValue = code
            item.CodingSchemeDesignator = "DCM"
            ds.DerivationCodeSequence.append(item)
        source = Dataset()
        source.ReferencedSOPClassUID = ds.SOPClassUID
        ds.SourceImageSequence = [source]
        if name == "aborted":
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize(("view", "side"), [("CC", "L"), ("MLO", "R")])
@pytest.mark.parametrize("suffix", ["dcm", "ima"])
def test_independent_projection_survives_aborted_sibling(
    tmp_path: Path, view: str, side: str, suffix: str
) -> None:
    for index in (1, 2):
        path = _write_ffdm(tmp_path / f"view{index}.{suffix if index == 1 else 'dcm'}")
        ds = dcmread(path)
        ds.SeriesDescription = "Mammo with Tomo"
        ds.InstanceNumber = index
        ds.SOPInstanceUID = f"1.2.826.0.1.3680043.10.700.1.1.{index}"
        ds.ImagePositionPatient = [0.0, 0.0, float(index)]
        if index == 1:
            ds.ExposureStatus = "ABORTED"
        else:
            ds.ViewPosition = view
            ds.ImageLaterality = side
            ds.ViewCodeSequence[0].CodeValue = "399162004" if view == "CC" else "399368009"
            ds.ViewCodeSequence[0].CodeMeaning = (
                "cranio-caudal" if view == "CC" else "medio-lateral oblique"
            )
        ds.save_as(path, enforce_file_format=True)
    for dbt in (True, False):
        assert (
            plan_mammography_collection(tmp_path, include_dbt=dbt)["summary"]["views_selected"] == 1
        )


@pytest.mark.parametrize("description", ["C-View", "S-View+"])
def test_named_synthetic_sibling_survives_aborted_exposure(
    tmp_path: Path, description: str
) -> None:
    for index in (1, 2):
        path = _write_synth(tmp_path / f"view{index}.dcm")
        ds = dcmread(path)
        ds.SOPInstanceUID = f"1.2.826.0.1.3680043.10.700.1.2.{index}"
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        ds.SeriesDescription = description
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.InstanceNumber = index
        if index == 1:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    for dbt in (True, False):
        report = plan_mammography_collection(tmp_path, include_dbt=dbt)
        assert report["summary"]["views_selected"] == 1
        assert report["summary"]["dbt_composition_inputs"] == 0


def test_raw_view_disagreement_prevents_composition(tmp_path: Path) -> None:
    paths = create_old_format_dbt_series(tmp_path, modality="MG")
    ds = dcmread(paths[0])
    ds.ViewPosition = "CC"
    ds.save_as(paths[0], enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_composition_inputs"] == 0


@pytest.mark.parametrize(
    "case",
    [
        "frame",
        "missing_type",
        "conflict",
        "independent",
        "missing_text",
        "no_order",
        "volumetric",
        "inferred",
        "contradictory",
        "named_stack",
    ],
)
@pytest.mark.parametrize("dbt", [True, False])
def test_mixed_blocked_series(tmp_path: Path, case: str, dbt: bool) -> None:
    paths = create_old_format_dbt_series(tmp_path, modality="MG")
    for index, path in enumerate(paths):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        if case == "missing_type":
            del ds.ImageType
            del ds.ImagePositionPatient
        if case == "frame" and index == 0:
            anatomy = Dataset()
            anatomy.FrameLaterality = ds.ImageLaterality
            del ds.ImageLaterality
            group = Dataset()
            group.FrameAnatomySequence = [anatomy]
            ds.SharedFunctionalGroupsSequence = [group]
        if case == "missing_text" and index == 1:
            del ds.SeriesDescription
        if case == "no_order" and index == 1:
            del ds.ImagePositionPatient
            del ds.InstanceNumber
        if case == "inferred":
            ds.SeriesDescription = "TOMO"
            ds.PresentationIntentType = "FOR PRESENTATION"
            ds.TomoClass = "TOMOSYNTHESIS"
            ds.NumberOfTomosynthesisSourceImages = 19
        if case == "contradictory":
            ds.ImageType = ["DERIVED", "PRIMARY", "GENERATED_2D", "TOMO"]
        if case == "named_stack":
            ds.SeriesDescription = "TOMO LMLO + C-View"
        if case == "volumetric":
            ds.SeriesDescription = "TOMO + C-View"
            ds.VolumetricProperties = "VOLUME"
            ds.ConcatenationUID = "1.2.826.0.1.3680043.10.700.3"
        if case == "conflict":
            ds.SeriesDescription = "TOMO + C-View"
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
        if case == "independent" and index == 0:
            ds.ImageType = ["ORIGINAL", "PRIMARY"]
            ds.SeriesDescription = "Routine"
        ds.save_as(path, enforce_file_format=True)
    report = plan_mammography_collection(tmp_path, include_dbt=dbt)
    assert report["summary"]["views_selected"] == int(case == "independent")


@pytest.mark.parametrize("case", ["equal", "signed_zero", "structured"])
def test_repeat_or_structured_synthetic_image_is_independent(tmp_path: Path, case: str) -> None:
    for index in (1, 2):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.SOPInstanceUID = f"1.2.826.0.1.3680043.10.700.1.1.{index}"
        ds.InstanceNumber = index
        ds.SeriesDescription = "Mammo with Tomo"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        if case == "structured":
            ds.TomoClass = "TOMOSYNTHESIS"
            ds.NumberOfTomosynthesisSourceImages = 19
        else:
            ds.ImagePositionPatient = [
                0.0,
                0.0,
                -0.0 if index == 1 and case == "signed_zero" else 0.0,
            ]
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("truncated", [False, True])
def test_batch_selection_blocks_surviving_slices(tmp_path: Path, truncated: bool) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    if truncated:
        path.write_bytes(path.read_bytes()[:-4])
    report = validate_directory(tmp_path)
    assert any(w["code"] == "selection_filter_warning" for w in report["files"][0]["warnings"])
    assert not any(view["selected"] for view in report["directory"]["selected_views"].values())
    assert all(not entry["selection"]["eligible"] for entry in report["files"])
    archive = tmp_path / "stack.zip"
    with ZipFile(archive, "w") as output:
        for source in tmp_path.glob("*.dcm"):
            output.write(source, source.name)
    assert all(not entry["selection"]["eligible"] for entry in validate_directory(archive)["files"])
    result = _run_cli("mammoselect", str(tmp_path), "--format", "json", "--allowed-types", "ffdm")
    assert result.returncode != 0
    assert "No valid mammogram files" in result.stderr


@pytest.mark.parametrize("mode", ["TOMO_SCOUT", "TOMO_SCOUT_PLUS", "TOMO_SCOUT_MINUS"])
def test_tomo_scout_alone_does_not_establish_a_stack(tmp_path: Path, mode: str) -> None:
    for index in (1, 2):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.InstanceNumber = index
        ds.ImageType = ["DERIVED", "PRIMARY"] + ([mode] if index == 2 else [])
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


def test_unrelated_study_reuses_series_uid(tmp_path: Path) -> None:
    for index in (1, 2):
        ds = create_mammogram_dicom(mammogram_type="TOMO", rows=16, columns=16)
        ds.StudyInstanceUID = f"1.2.826.0.1.3680043.10.700.{index}"
        ds.SeriesInstanceUID = "1.2.826.0.1.3680043.10.700.4"
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_multiframe_volume_candidates"] == 1


def test_non_dbt_series_does_not_require_mammography_sop(tmp_path: Path) -> None:
    for index in (1, 2):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.1"
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1
