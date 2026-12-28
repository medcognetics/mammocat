"""Tests for collection-level mammography input planning."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path
from zipfile import ZipFile

import pytest
from pydicom import Dataset, dcmread
from pydicom.uid import UID, generate_uid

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
        sop_instance_uid=generate_uid(),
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
        sop_instance_uid=generate_uid(),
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
    "view",
    [
        "SPECIMEN",
        "BREAST SPECIMEN",
        "SPECIMEN VIEW",
        "LSPECIMEN",
        "RIGHTSPECIMEN",
        "SPECIMENM",
        "SPECIMENID",
        "LSPECIMENID",
        "RSPECIMENM",
    ],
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


@pytest.mark.parametrize("maximum", [False, True])
def test_keep_structured_mip_sibling(tmp_path: Path, maximum: bool) -> None:
    for name in ("aborted", "routine"):
        path = _write_ffdm(tmp_path / f"{name}.dcm")
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SeriesDescription = "Laplacian MIP synthetic 2D"
        if maximum:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "MAXIMUM"]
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


@pytest.mark.parametrize(
    "mode",
    [
        "TOMO_SCOUT",
        "TOMO_SCOUT_PLUS",
        "TOMO_SCOUT_MINUS",
        "STEREO_SCOUT",
        "STEREO_SCOUT_PLUS",
        "STEREO_SCOUT_MINUS",
        "POSTFIRE_MINUS",
        "PREFIRE_PLUS",
    ],
)
@pytest.mark.filterwarnings(
    "ignore:The value length .* exceeds the maximum length of 16 allowed for VR CS:UserWarning"
)
@pytest.mark.parametrize("case", ["ordinary", "spatial", "aborted"])
def test_interventional_image_alone_does_not_establish_a_stack(
    tmp_path: Path, mode: str, case: str
) -> None:
    for index in (1, 2):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.InstanceNumber = index
        if case == "spatial":
            ds.ImagePositionPatient = [0.0, 0.0, float(index)]
        if case == "aborted" and index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.ImageType = ["DERIVED", "PRIMARY"] + ([mode] if index == 2 else [])
        ds.SeriesDescription = "Mammo with Tomo"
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


@pytest.mark.parametrize("case", ["middle", "endpoint", "ct_storage", "silent"])
def test_incomplete_stack_cannot_supply_2d(tmp_path: Path, case: str) -> None:
    count = 3 if case == "middle" else 2
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case == "ct_storage":
            ds.SeriesDescription = "DBT LMLO"
        else:
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        if case in ("middle", "endpoint") and index == 1:
            del ds.StudyInstanceUID
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
        if case == "silent" and index == count - 1:
            path.rename(path.with_suffix(".ima"))
    for dbt in (True, False):
        report = plan_mammography_collection(tmp_path, include_dbt=dbt)
        assert report["summary"]["views_selected"] == 0
        assert report["summary"]["dbt_composition_inputs"] == 0
        assert any("incomplete DBT stack" in warning for warning in report["warnings"])


def test_non_mg_endpoint_with_distinct_projection_keeps_mg_view(tmp_path: Path) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index == 0:
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        else:
            ds.Modality = "CT"
            ds.ExposureStatus = "ABORTED"
            ds.ImageLaterality = "R"
            ds.ViewPosition = "CC"
            ds.ViewCodeSequence[0].CodeValue = "399162004"
            ds.ViewCodeSequence[0].CodeMeaning = "cranio-caudal"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("modality", ["CT", "MG"])
def test_description_only_view_cannot_separate_slices(tmp_path: Path, modality: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SeriesDescription = "TOMO"
        if index == 1:
            ds.Modality = modality
            ds.ExposureStatus = "ABORTED"
            del ds.ViewCodeSequence
            ds.StudyDescription = "Follow up after specimen radiograph"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize(
    "field", ["VolumetricProperties", "ConcatenationUID", "SOPInstanceUIDOfConcatenationSource"]
)
@pytest.mark.parametrize("biopsy", [False, True])
def test_volume_attributes_identify_unnamed_stack(tmp_path: Path, field: str, biopsy: bool) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        del ds.SeriesDescription
        if index == 2 and biopsy:
            ds.PaddleDescription = "BIOPSY"
        if index == 2 or (index and not biopsy):
            setattr(
                ds,
                field,
                "VOLUME" if field == "VolumetricProperties" else "1.2.826.0.1.3680043.10.700.3",
            )
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


def test_independent_tomo_2d_with_copied_volume_tags(tmp_path: Path) -> None:
    for index in (1, 2):
        path = _write_synth(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.VolumetricProperties = "VOLUME"
        ds.ConcatenationUID = "1.2.826.0.1.3680043.10.700.5"
        if index == 2:
            ds.ImageLaterality = "R"
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize(
    "case", ["volume", "original", "side_conflict", "copied_2d", "copied_only_z", "copied_spatial"]
)
def test_explicit_stack_markers_and_siblings(tmp_path: Path, case: str) -> None:
    count = 3 if case.startswith("copied") else 2
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SeriesDescription = "MG"
        if case == "original" or (case == "copied_only_z" and index != 0):
            del ds.ImagePositionPatient
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
            ds.ImageType = ["DERIVED", "PRIMARY", "VOLUME" if case == "volume" else "TOMO"]
            if case == "original":
                ds.ImageType = ["ORIGINAL", "PRIMARY", "TOMO"]
            if case == "side_conflict":
                ds.Modality = "CT"
                ds.ImageLaterality = "R"
                ds.Laterality = "L"
        if case.startswith("copied") and index == 0:
            if case == "copied_2d":
                del ds.ImagePositionPatient
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
            ds.VolumetricProperties = "VOLUME"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case.startswith("copied")
    )


@pytest.mark.parametrize(("first", "second"), [("LCC", "LMLO"), ("CCID", "MLOID")])
def test_distinct_structured_aliases_preserve_projection(
    tmp_path: Path, first: str, second: str
) -> None:
    for index, view in enumerate([first, second]):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.InstanceNumber = index + 1
        ds.ViewPosition = view
        del ds.ViewCodeSequence
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SeriesDescription = "Mammo with Tomo"
        if index == 0:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("conflict", ["view", "bilateral", "unsupported", "alias", "per_frame"])
def test_conflicting_ct_fields_do_not_split_a_stack(tmp_path: Path, conflict: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index:
            ds.Modality = "CT"
            ds.ExposureStatus = "ABORTED"
            if conflict == "per_frame":
                ds.ImageLaterality = "R"
                item = Dataset()
                anatomy = Dataset()
                anatomy.FrameLaterality = "L"
                item.FrameAnatomySequence = [anatomy]
                ds.PerFrameFunctionalGroupsSequence = [item]
            elif conflict in ("view", "alias"):
                ds.ViewPosition = "CC MLO" if conflict == "view" else "CC"
                ds.ViewCodeSequence[0].CodeValue = "399162004"
                ds.ViewCodeSequence[0].CodeMeaning = (
                    "cranio-caudal" if conflict == "view" else "LMLO"
                )
            else:
                ds.ImageLaterality = "LEFT" if conflict == "unsupported" else "B"
                ds.Laterality = "R"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


def test_repeated_z_with_slice_markers(tmp_path: Path) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=4, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"] + ([] if index == 1 else ["TOMO"])
        ds.ImagePositionPatient = [0.0, 0.0, 0.0]
        if index == 3:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


def test_copied_synthetic_position_cannot_establish_stack(tmp_path: Path) -> None:
    for index in (1, 2, 3):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.InstanceNumber = index
        ds.SeriesDescription = "Mammo"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index == 3:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
            ds.VolumetricProperties = "VOLUME"
            ds.ImagePositionPatient = [0.0, 0.0, 1.0]
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("mode", ["SPECIMEN", "SUBTRACTION", "SPECIMEN+TOMO_SCOUT", "TOMO_SCOUT"])
def test_excluded_non_slice_does_not_establish_stack(tmp_path: Path, mode: str) -> None:
    for index in (1, 2):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.InstanceNumber = index
        ds.SeriesDescription = "Mammo with Tomo"
        ds.ImageType = ["DERIVED", "PRIMARY"] + (
            mode.split("+") if index == 2 else ["POST_CONTRAST"]
        )
        if mode == "TOMO_SCOUT" and index == 2:
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("marker", [True, False])
def test_original_exposures_require_explicit_stack_evidence(tmp_path: Path, marker: bool) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=3, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["ORIGINAL", "PRIMARY"] + (["TOMO"] if marker and index == 2 else [])
        ds.SeriesDescription = "Mammo with Tomo"
        del ds.ImagePositionPatient
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(not marker)


def test_specimen_meaning_overrides_conventional_code_for_selection(tmp_path: Path) -> None:
    path = _write_ffdm(tmp_path / "conflict.dcm")
    ds = dcmread(path)
    ds.ViewCodeSequence[0].CodeMeaning = "SPECIMEN"
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("mode", ["single", "pair", "other_side", "same_side"])
def test_only_compatible_stack_evidence_can_suppress_views(tmp_path: Path, mode: str) -> None:
    count = 2 if mode == "single" else 3
    for index in range(count):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.SeriesDescription = "Mammo with Tomo"
        ds.InstanceNumber = index + 1
        ds.ImageType = ["ORIGINAL", "PRIMARY"]
        if mode in ("same_side", "other_side"):
            ds.ImageType = ["DERIVED", "PRIMARY", "POST_CONTRAST"]
            if index == 2:
                ds.ImageLaterality = "R" if mode == "other_side" else "L"
                ds.ImageType = ["DERIVED", "PRIMARY", "SUBTRACTION"]
        elif index > 0:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
            ds.VolumetricProperties = "VOLUME"
            ds.ImagePositionPatient = [0.0, 0.0, float(index)]
        elif mode == "single":
            ds.ImagePositionPatient = [0.0, 0.0, 0.0]
        if index == (0 if mode == "pair" else count - 1):
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("field", ["ConcatenationUID", "SOPInstanceUIDOfConcatenationSource"])
@pytest.mark.parametrize("copied_name", [False, True])
def test_rejected_concatenation_without_series(
    tmp_path: Path, field: str, copied_name: bool
) -> None:
    for index in range(3):
        ds = create_mammogram_dicom(mammogram_type="TOMO", rows=16, columns=16)
        ds.StudyInstanceUID = "1.2.3"
        ds.SeriesInstanceUID = "1.2.3.4"
        ds.SOPInstanceUID = f"1.2.3.4.{index}"
        setattr(ds, field, "1.2.3.5")
        if copied_name:
            ds.SeriesDescription = "C-View"
            ds.ImageType = ["DERIVED", "PRIMARY"]
        if index == 2:
            del ds.SeriesInstanceUID
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_multiframe_volume_candidates"] == 0


@pytest.mark.parametrize("missing_z", [True, False])
@pytest.mark.parametrize("aborted", [False, True])
def test_excluded_biopsy_endpoint_preserves_stack_warning(
    tmp_path: Path, missing_z: bool, aborted: bool
) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=3, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if missing_z:
            del ds.ImagePositionPatient
        if index == 2:
            if aborted:
                ds.ExposureStatus = "ABORTED"
            ds.PaddleDescription = "BIOPSY"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("same_side", [True, False])
@pytest.mark.parametrize("storage", ["MG", "BT", "foreign"])
def test_named_synthetic_with_source_uid_on_other_breast(
    tmp_path: Path, same_side: bool, storage: str
) -> None:
    for index in (1, 2):
        ds = dcmread(_write_synth(tmp_path / f"{index}.dcm"))
        ds.SeriesDescription = "C-View"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if storage == "BT":
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        if storage == "foreign":
            ds.ConcatenationUID = f"1.2.3.{index}"
            if index == 1:
                foreign = dcmread(_write_synth(tmp_path / "foreign.dcm"))
                foreign.StudyInstanceUID = "1.2.7"
                foreign.SeriesInstanceUID = "1.2.7.1"
                foreign.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
                foreign.ConcatenationUID = ds.ConcatenationUID
                foreign.save_as(tmp_path / "foreign.dcm", enforce_file_format=True)
        ds.SOPInstanceUIDOfConcatenationSource = f"1.2.3.{index}"
        ds.InstanceNumber = index
        if index == 2 and same_side:
            ds.ExposureStatus = "ABORTED"
        elif index == 2:
            ds.ImageLaterality = "R"
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("mode", ["legacy", "named", "bridge"])
def test_endpoint_evidence_survives_partial_metadata(tmp_path: Path, mode: str) -> None:
    count = {"legacy": 2, "named": 3, "bridge": 4}[mode]
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if mode != "legacy" or index == 0:
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        if mode == "bridge" and index >= 2:
            ds.ConcatenationUID = "1.2.3.5"
        if mode == "named":
            ds.SeriesDescription = "TOMO + C-View"
            ds.VolumetricProperties = "VOLUME"
            del ds.ImagePositionPatient
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
            if mode == "bridge":
                del ds.SeriesInstanceUID
            elif mode == "legacy":
                ds.PaddleDescription = "BIOPSY"
                ds.Modality = "CT"
            else:
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
        ds.save_as(path, enforce_file_format=True)
    report = plan_mammography_collection(tmp_path)
    assert report["summary"]["dbt_composition_inputs"] == 0
    assert report["summary"]["views_selected"] == 0


def test_rejected_synthetic_does_not_seed_other_series(tmp_path: Path) -> None:
    for index in (1, 2):
        ds = create_mammogram_dicom(
            mammogram_type="TOMO" if index == 1 else "SYNTH", rows=16, columns=16
        )
        ds.StudyInstanceUID = "1.2.3"
        ds.SOPInstanceUID = f"1.2.3.{index}.1"
        ds.SeriesInstanceUID = f"1.2.3.{index}"
        ds.SOPInstanceUIDOfConcatenationSource = "1.2.3.5"
        if index == 2:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_multiframe_volume_candidates"] == 1


@pytest.mark.parametrize(
    "group", ["SharedFunctionalGroupsSequence", "PerFrameFunctionalGroupsSequence"]
)
@pytest.mark.parametrize(
    "sequence", ["XRay3DFrameTypeSequence", "FramePixelDataPropertiesSequence"]
)
def test_mixed_volume_cannot_include_subtraction(tmp_path: Path, group: str, sequence: str) -> None:
    ds = create_mammogram_dicom(mammogram_type="TOMO", rows=16, columns=16)
    ds.ImageType = ["DERIVED", "PRIMARY", "TOMO", "MIXED"]
    item = Dataset()
    frame = Dataset()
    frame.FrameType = ["DERIVED", "PRIMARY", "TOMO", "SUBTRACTION"]
    setattr(item, sequence, [frame])
    setattr(ds, group, [item])
    ds.save_as(tmp_path / "mixed.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_multiframe_volume_candidates"] == 0


def test_named_single_frame_still_links_to_rejected_concatenation(tmp_path: Path) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SeriesDescription = "TOMO + C-View"
        ds.ImageType = ["DERIVED", "PRIMARY"] + (["TOMO"] if index else [])
        ds.ConcatenationUID = "1.2.3.5"
        del ds.ImagePositionPatient
        del ds.InstanceNumber
        if index:
            del ds.SeriesInstanceUID
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


def test_nonstandard_extension_is_evidence_only(tmp_path: Path) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=3, modality="MG")
    ):
        ds = dcmread(path)
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    path.rename(path.with_suffix(".ima"))
    archive = tmp_path / "stack.zip"
    with ZipFile(archive, "w") as output:
        for source in tmp_path.iterdir():
            if source != archive:
                output.write(source, source.name)
    for source in (archive, tmp_path):
        files = validate_directory(source)["files"]
        assert len(files) == 2
        assert all(not entry["selection"]["eligible"] for entry in files)
    assert (
        _run_cli(
            "mammoselect", str(tmp_path), "--format", "json", "--allowed-types", "ffdm"
        ).returncode
        != 0
    )


@pytest.mark.parametrize("mode", ["contrast", "linked"])
def test_stack_ordering_from_partial_endpoints(tmp_path: Path, mode: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=3, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if mode == "contrast":
            del ds.ImagePositionPatient
            if index != 1:
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO", "POST_CONTRAST"]
        else:
            if index:
                ds.ConcatenationUID = "1.2.3.5"
            if index == 1:
                del ds.ImagePositionPatient
                del ds.InstanceNumber
            if index == 2:
                del ds.SeriesInstanceUID
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


def test_unresolved_view_cannot_combine_incompatible_projections(tmp_path: Path) -> None:
    for index, view in enumerate((None, "CC", "ML")):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.SeriesDescription = "TOMO LMLO"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        del ds.ViewCodeSequence
        if view:
            ds.ExposureStatus = "ABORTED"
            ds.InstanceNumber = index
            ds.ViewPosition = view
        else:
            del ds.ViewPosition
            if "InstanceNumber" in ds:
                del ds.InstanceNumber
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("case", ["frame", "dbt", "private"])
def test_structured_partial_stack(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case == "dbt":
            ds.SeriesDescription = "DBT + C-View"
            ds.VolumetricProperties = "VOLUME"
            del ds.ImagePositionPatient
        if index:
            ds.ExposureStatus = "ABORTED"
            if case == "private":
                ds.ViewPosition = ""
                item = ds.ViewCodeSequence[0]
                item.CodingSchemeDesignator = "99VENDOR"
                item.CodeValue = "PRIVATE_CC"
                item.CodeMeaning = "cranio-caudal"
            elif case == "frame":
                ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
                group = Dataset()
                frame = Dataset()
                frame.FrameType = ["DERIVED", "PRIMARY", "TOMO", "SUBTRACTION"]
                group.XRay3DFrameTypeSequence = [frame]
                ds.PerFrameFunctionalGroupsSequence = [group]
            else:
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("mode", ["target", "paddle", "empty"])
def test_structured_procedure_exclusions(tmp_path: Path, mode: str) -> None:
    path = _write_ffdm(tmp_path / "procedure.dcm")
    ds = dcmread(path)
    item = Dataset()
    if mode == "paddle":
        item.PaddleDescription = "5X5 Stereo"
        ds.XRay3DAcquisitionSequence = [Dataset(), item]
    elif mode == "target":
        item.TargetUID = "1.2.3.4"
        ds.BiopsyTargetSequence = [item]
    else:
        ds.BiopsyTargetSequence = []
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        mode == "empty"
    )


@pytest.mark.parametrize("case", ["collision", "corrupt"])
def test_zip_evidence_must_be_unambiguous(tmp_path: Path, case: str) -> None:
    data = _write_ffdm(tmp_path / "view.dcm").read_bytes()
    archive = tmp_path / "stack.zip"
    with ZipFile(archive, "w") as output:
        output.writestr("view.dcm", data)
        output.writestr("stack/a.ima", data if case == "collision" else data[:133])
        if case == "collision":
            output.writestr("stack/./a.ima", data)
    with pytest.raises(RuntimeError):
        validate_directory(archive)


def test_frame_type_does_not_change_conversion_inputs(tmp_path: Path) -> None:
    for path in create_old_format_dbt_series(tmp_path, modality="MG"):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.SeriesDescription = "Routine"
        ds.ViewPosition = "MLO"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        group = Dataset()
        frame = Dataset()
        frame.FrameType = ["DERIVED", "PRIMARY", "TOMO_2D", "NONE"]
        group.XRay3DFrameTypeSequence = [frame]
        ds.PerFrameFunctionalGroupsSequence = [group]
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_composition_inputs"] == 0


def test_rejected_multiframe_preserves_ordered_slice_exclusion(tmp_path: Path) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index == 2:
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
            ds.ExposureStatus = "ABORTED"
            ds.NumberOfFrames = 2
            ds.PixelData = ds.PixelData * 2
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


def test_zip_checks_evidence_crc_after_pixel_data(tmp_path: Path) -> None:
    path = _write_ffdm(tmp_path / "view.dcm")
    ds = dcmread(path)
    ds.PixelData = bytes(1024 * 1024)
    ds["PixelData"].VR = "OW"
    ds.save_as(path, enforce_file_format=True)
    data = path.read_bytes()
    archive = tmp_path / "stack.zip"
    with ZipFile(archive, "w") as output:
        output.writestr("view.dcm", data)
        output.writestr("stack/a.ima", data)
    buf = bytearray(archive.read_bytes())
    buf[buf.rindex(data) + len(data) - 1] ^= 1
    archive.write_bytes(buf)
    with pytest.raises(RuntimeError):
        validate_directory(archive)


@pytest.mark.parametrize("reverse", [True, False])
def test_overlapping_rejected_components_are_order_independent(
    tmp_path: Path, reverse: bool
) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=4, modality="MG")
    ):
        ds = dcmread(path)
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        if index in (0, 1):
            del ds.StudyInstanceUID
            ds.ExposureStatus = "ABORTED"
        if index == int(reverse):
            ds.SeriesInstanceUID = "1.2.3.5"
            ds.ConcatenationUID = "1.2.3.6"
        elif index != 3:
            del ds.InstanceNumber
            del ds.ImagePositionPatient
        if index == 2:
            ds.ConcatenationUID = "1.2.3.6"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("mode", ["biopsy", "synthetic", "routine"])
def test_rejected_member_contributes_only_applicable_evidence(tmp_path: Path, mode: str) -> None:
    count = 2 if mode == "routine" else 3
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if mode == "routine":
            ds.SeriesDescription = "TOMO + C-View"
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
            if mode == "synthetic":
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
            elif mode == "biopsy":
                ds.PaddleDescription = "BIOPSY"
            else:
                ds.ImageType = ["ORIGINAL", "PRIMARY"]
                ds.SeriesDescription = "Routine"
        elif mode == "biopsy":
            del ds.SeriesDescription
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        mode == "routine"
    )


@pytest.mark.parametrize("frame_level", [True, False])
@pytest.mark.parametrize("kind", ["NONE", "MAXIMUM", "MEAN", "GENERATED_2D"])
def test_reconstruction_in_blocked_series(tmp_path: Path, kind: str, frame_level: bool) -> None:
    for index in range(3):
        path = _write_ffdm(tmp_path / f"{index}.dcm")
        ds = dcmread(path)
        ds.InstanceNumber = index + 1
        ds.SeriesDescription = "Routine"
        fields = ["ORIGINAL", "PRIMARY", "TOMOSYNTHESIS", kind]
        if frame_level:
            group = Dataset()
            frame = Dataset()
            frame.FrameType = fields
            group.XRay3DFrameTypeSequence = [frame]
            ds.PerFrameFunctionalGroupsSequence = [group]
        else:
            ds.ImageType = fields
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        kind == "GENERATED_2D"
    )


def test_specimen_description_beats_conventional_view(tmp_path: Path) -> None:
    path = _write_ffdm(tmp_path / "sample.dcm")
    ds = dcmread(path)
    item = Dataset()
    item.SpecimenIdentifier = "SYNTHETIC"
    item.SpecimenUID = "1.2.3.4"
    ds.SpecimenDescriptionSequence = [item]
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("mode", ["volume", "opposite", "projection", "subtraction"])
def test_ordered_slice_evidence_across_projections(tmp_path: Path, mode: str) -> None:
    count = 3 if mode == "volume" else 4 if mode == "opposite" else 2
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if mode == "volume":
            del ds.SeriesDescription
        if mode == "projection":
            ds.ImageType = ["ORIGINAL", "PRIMARY", "TOMO_PROJ", "NONE"]
        if mode == "subtraction":
            del ds.ImagePositionPatient
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
            if mode in ("opposite", "projection"):
                ds.ImageLaterality = "R"
            if mode == "volume":
                ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
                ds.NumberOfFrames = 2
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
                ds.PixelData = ds.PixelData * 2
            if mode == "subtraction":
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "SUBTRACTION"]
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        mode in ("projection", "subtraction")
    )


@pytest.mark.parametrize("tag", ["BiopsyTargetSequence", "SpecimenDescriptionSequence"])
def test_last_frame_procedure_evidence(tmp_path: Path, tag: str) -> None:
    ds = create_mammogram_dicom(mammogram_type="TOMO", rows=16, columns=16)
    group = Dataset()
    item = Dataset()
    item.TargetUID = "1.2.3.5"
    setattr(group, tag, [item])
    ds.PerFrameFunctionalGroupsSequence = [Dataset() for _ in range(int(ds.NumberOfFrames) - 1)] + [
        group
    ]
    ds.save_as(tmp_path / "volume.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_multiframe_volume_candidates"] == 0


@pytest.mark.parametrize("case", ["plane", "opposite", "contrast", "low", "synthetic"])
def test_independent_ordering_inputs(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case == "plane":
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
            ds.SeriesDescription = "C-View"
            group = Dataset()
            plane = Dataset()
            plane.ImagePositionPatient = ds.ImagePositionPatient
            group.PlanePositionSequence = [plane]
            ds.PerFrameFunctionalGroupsSequence = [group]
        elif case == "opposite" and index == 2:
            ds.ImageLaterality = "R"
        elif case == "contrast":
            ds.ImageType = (
                ["DERIVED", "PRIMARY"] + (["TOMO"] if index == 2 else []) + ["POST_CONTRAST"]
            )
        elif case == "low":
            ds.ImageType = (
                ["ORIGINAL", "PRIMARY", "POST_CONTRAST", "LOW_ENERGY"]
                if index == 0
                else ["DERIVED", "PRIMARY", "TOMO"]
            )
        elif case == "synthetic":
            ds.SeriesDescription = "Mammo"
            if index == 2:
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
                ds.SeriesDescription = "TOMO + C-View"
        del ds.ImagePositionPatient
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case in ("low", "synthetic")
    )


@pytest.mark.parametrize("mode", ["RECOMBINED", "LOW_ENERGY"])
def test_ge_cesm_processing(tmp_path: Path, mode: str) -> None:
    path = _write_ffdm(tmp_path / "contrast.dcm")
    ds = dcmread(path)
    ds.Manufacturer = "GE MEDICAL SYSTEMS"
    ds.ManufacturerModelName = "Senographe DS"
    ds.ImageType = ["DERIVED", "PRIMARY", "POST_CONTRAST", mode]
    ds.AcquisitionDeviceProcessingDescription = "CESM_" + mode
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        mode == "LOW_ENERGY"
    )


def test_failed_endpoint_keeps_both_reasons(tmp_path: Path) -> None:
    path = _write_ffdm(tmp_path / "failed.dcm")
    ds = dcmread(path)
    ds.Modality = "CT"
    ds.ExposureStatus = "ABORTED"
    ds.save_as(path, enforce_file_format=True)
    assert {"failed_exposure", "extraction_failed"} <= set(
        validate_dicom(path)["files"][0]["selection"]["filtered_by"]
    )


@pytest.mark.parametrize("case", ["mixed", "shared", "frame", "rows", "columns"])
def test_alternate_geometry_does_not_hide_stack(tmp_path: Path, case: str) -> None:
    count = 3 if case == "mixed" else 2
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case == "mixed":
            del ds.SeriesDescription
            if index == 2:
                ds.NumberOfFrames = 2
                ds.ImageType = ["DERIVED", "PRIMARY", "MIXED", "MIXED"]
                frames = []
                for kind in ("NONE", "SUBTRACTION"):
                    item = Dataset()
                    frame = Dataset()
                    frame.FrameType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", kind]
                    item.XRay3DFrameTypeSequence = [frame]
                    frames.append(item)
                ds.PerFrameFunctionalGroupsSequence = frames
                ds.PixelData = ds.PixelData * 2
        elif case in ("shared", "frame"):
            item = Dataset()
            plane = Dataset()
            plane.ImagePositionPatient = [0.0, 0.0, 0.0]
            item.PlanePositionSequence = [plane]
            setattr(
                ds,
                "SharedFunctionalGroupsSequence"
                if case == "shared"
                else "PerFrameFunctionalGroupsSequence",
                [item],
            )
        elif index:
            setattr(ds, case.title(), 0)
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("meta_only", [True, False])
def test_rejected_source_volume_blocks_concatenated_parts(tmp_path: Path, meta_only: bool) -> None:
    for index in range(3):
        ds = create_mammogram_dicom(mammogram_type="TOMO", rows=16, columns=16)
        ds.SOPInstanceUID = f"1.2.3.4.{index}"
        if meta_only and not index:
            ds.file_meta.MediaStorageSOPInstanceUID = UID(ds.SOPInstanceUID)
            del ds.SOPInstanceUID
        ds.StudyInstanceUID = "1.2.3"
        ds.SeriesInstanceUID = "1.2.3.4"
        if index:
            ds.SOPInstanceUIDOfConcatenationSource = "1.2.3.4.0"
        else:
            del ds.SeriesInstanceUID
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_multiframe_volume_candidates"] == 0


def test_senographe_ds_gridless_stereo(tmp_path: Path) -> None:
    path = _write_ffdm(tmp_path / "stereo.dcm")
    ds = dcmread(path)
    ds.Manufacturer = "GE MEDICAL SYSTEMS"
    ds.ManufacturerModelName = "Senographe DS"
    ds.Rows = 707
    ds.Columns = 989
    ds.Grid = "NONE"
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("case", ["volume", "scout", "named", "numbered"])
def test_volume_and_scout_ordering_roles(tmp_path: Path, case: str) -> None:
    count = 2 if case == "scout" else 3
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case == "volume":
            del ds.SeriesDescription
            if index == 2:
                ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
                ds.NumberOfFrames = 2
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
                ds.PixelData = ds.PixelData * 2
            elif index == 0:
                ds.ExposureStatus = "ABORTED"
        elif case == "scout":
            ds.ImageType = ["ORIGINAL", "PRIMARY"]
            if index:
                ds.ImageType = ["ORIGINAL", "PRIMARY", "TOMO_SCOUT"]
                ds.VolumetricProperties = "VOLUME"
        elif index == 0:
            ds.SeriesDescription = "C-View"
            del ds.ImagePositionPatient
            if case == "named":
                del ds.InstanceNumber
        else:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
            if index == 2:
                ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case != "volume"
    )


def test_stereotactic_paddle(tmp_path: Path) -> None:
    test_acquisition_exclusion(
        tmp_path, {"PaddleDescription": "5X5 STEREOTACTIC"}, "interventional"
    )


@pytest.mark.parametrize("mode", ["storage", "meta", "scout", "stack", "other_stack"])
def test_storage_and_structured_ordering(tmp_path: Path, mode: str) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.SeriesDescription = "Routine"
        if mode == "storage" and index == 2:
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
            ds.PaddleDescription = "BIOPSY"
        if mode != "storage":
            del ds.ImagePositionPatient
        if mode == "meta":
            del ds.SOPClassUID
            ds.file_meta.MediaStorageSOPClassUID = UID("1.2.840.10008.5.1.4.1.1.13.1.3")
        if mode == "scout" and index == 2:
            ds.SeriesDescription = "TOMO SCOUT"
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_SCOUT"]
        if mode.endswith("stack"):
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
            ds.SeriesDescription = "TOMO + C-View"
            dim = Dataset()
            dim.DimensionOrganizationUID = "1.2.3.5"
            ds.DimensionOrganizationSequence = [dim]
            group = Dataset()
            content = Dataset()
            content.StackID = str(index) if mode == "other_stack" else "A"
            content.InStackPositionNumber = index + 1
            group.FrameContentSequence = [content]
            ds.PerFrameFunctionalGroupsSequence = [group]
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        mode in ("scout", "other_stack")
    )


@pytest.mark.parametrize(
    "case", ["x", "in_plane", "in_plane_z", "shared", "stack", "contrast", "mixed"]
)
def test_confirmed_ordering_survives_partial_types(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case in ("x", "in_plane", "in_plane_z", "shared"):
            ds.ImageOrientationPatient = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
            ds.ImagePositionPatient = (
                [0.0, 0.0, float(index)]
                if case == "in_plane_z"
                else [0.0, float(index), 0.0]
                if case == "in_plane"
                else [float(index), 0.0, 0.0]
            )
            if case == "shared":
                group = Dataset()
                orient = Dataset()
                orient.ImageOrientationPatient = ds.ImageOrientationPatient
                group.PlaneOrientationSequence = [orient]
                ds.SharedFunctionalGroupsSequence = [group]
                del ds.ImageOrientationPatient
        else:
            del ds.SeriesDescription
        if case in ("stack", "contrast"):
            ds.ImageType = ["ORIGINAL", "PRIMARY"] + (
                ["POST_CONTRAST"] if case == "contrast" else []
            )
            del ds.ImagePositionPatient
            dim = Dataset()
            dim.DimensionOrganizationUID = "1.2.3.5"
            ds.DimensionOrganizationSequence = [dim]
            group = Dataset()
            content = Dataset()
            content.StackID = "A"
            content.InStackPositionNumber = index + 1
            group.FrameContentSequence = [content]
            ds.PerFrameFunctionalGroupsSequence = [group]
        if case == "mixed" and index == 2:
            ds.NumberOfFrames = 2
            ds.ImageType = ["DERIVED", "PRIMARY", "MIXED", "MIXED"]
            groups = []
            for mode in ("TOMOSYNTHESIS", "TOMO_SCOUT"):
                group = Dataset()
                frame = Dataset()
                frame.FrameType = ["DERIVED", "PRIMARY", mode, "NONE"]
                group.XRay3DFrameTypeSequence = [frame]
                groups.append(group)
            ds.PerFrameFunctionalGroupsSequence = groups
            ds.PixelData = ds.PixelData * 2
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case.startswith("in_plane")
    )


@pytest.mark.parametrize("case", ["shared", "missing", "different"])
@pytest.mark.parametrize("first", [True, False])
def test_plane_order_is_independent_of_first_header(tmp_path: Path, case: str, first: bool) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.ImageOrientationPatient = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
        if case == "shared":
            group = Dataset()
            orient = Dataset()
            orient.ImageOrientationPatient = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
            group.PlaneOrientationSequence = [orient]
            ds.SharedFunctionalGroupsSequence = [group]
            frame = Dataset()
            pos = Dataset()
            pos.ImagePositionPatient = ds.ImagePositionPatient
            frame.PlanePositionSequence = [pos]
            ds.PerFrameFunctionalGroupsSequence = [frame]
            del ds.ImagePositionPatient
        else:
            ds.ImagePositionPatient = [float(index), 0.0, 0.0]
        if index == (0 if first else 2):
            ds.ExposureStatus = "ABORTED"
            if case == "different":
                ds.ImageOrientationPatient = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
            elif case == "missing":
                del ds.ImageOrientationPatient
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


def test_stack_id_without_position_still_separates_views(tmp_path: Path) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        dim = Dataset()
        dim.DimensionOrganizationUID = "1.2.3.5"
        ds.DimensionOrganizationSequence = [dim]
        group = Dataset()
        content = Dataset()
        content.StackID = str(index)
        if not index:
            content.InStackPositionNumber = 1
        else:
            ds.ExposureStatus = "ABORTED"
        group.FrameContentSequence = [content]
        ds.PerFrameFunctionalGroupsSequence = [group]
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


def test_blocked_record_has_one_ranking_warning(tmp_path: Path) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.ViewPosition = "MLOM"
        if index:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    warnings = validate_directory(tmp_path)["files"][0]["warnings"]
    assert sum(w["code"] == "selection_ranking_warning" for w in warnings) == 1


@pytest.mark.parametrize(
    "case", ["missing", "within", "cross", "different", "no_series", "no_ordinal"]
)
def test_two_member_stack_links_and_coordinates(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case in ("missing", "within", "different"):
            ds.ImageOrientationPatient = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
            if case != "within":
                ds.ImagePositionPatient = [float(index), 0.0, 0.0]
            if case == "different":
                ds.FrameOfReferenceUID = f"1.2.3.{index}"
            elif index:
                del ds.ImageOrientationPatient
        elif case == "cross":
            group = Dataset()
            plane = Dataset()
            plane.ImagePositionPatient = [0.0, 0.0, float(1 - index)]
            group.PlanePositionSequence = [plane]
            if index:
                del ds.ImagePositionPatient
                ds.SharedFunctionalGroupsSequence = [group]
            else:
                ds.PerFrameFunctionalGroupsSequence = [group]
        else:
            ds.SeriesDescription = "C-View"
            del ds.ImagePositionPatient
            del ds.InstanceNumber
            dim = Dataset()
            dim.DimensionOrganizationUID = "1.2.3.5"
            ds.DimensionOrganizationSequence = [dim]
            group = Dataset()
            content = Dataset()
            content.StackID = "A"
            if not index or case != "no_ordinal":
                content.InStackPositionNumber = 2 - index
            group.FrameContentSequence = [content]
            ds.PerFrameFunctionalGroupsSequence = [group]
            if index and case == "no_series":
                del ds.SeriesInstanceUID
        if index:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case in ("within", "different")
    )


@pytest.mark.parametrize("survivor", ["single", "multi"])
def test_multiframe_last_stack_links_missing_series(tmp_path: Path, survivor: str) -> None:
    for index in (0, 1):
        ds = create_mammogram_dicom(
            mammogram_type="TOMO" if index or survivor == "multi" else "FFDM", rows=16, columns=16
        )
        ds.PresentationIntentType = "FOR PRESENTATION"
        ds.StudyInstanceUID = "1.2.3"
        ds.SeriesInstanceUID = "1.2.3.4"
        ds.SOPInstanceUID = f"1.2.3.4.{index}"
        dim = Dataset()
        dim.DimensionOrganizationUID = "1.2.3.5"
        ds.DimensionOrganizationSequence = [dim]
        groups = []
        count = int(ds.get("NumberOfFrames", 1))
        for n in range(count):
            group = Dataset()
            item = Dataset()
            item.StackID = "shared" if n == count - 1 else f"other{index}"
            item.InStackPositionNumber = n + 1
            group.FrameContentSequence = [item]
            groups.append(group)
        ds.PerFrameFunctionalGroupsSequence = groups
        if index:
            del ds.SeriesInstanceUID
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
        if not index and survivor == "single":
            assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1
    report = plan_mammography_collection(tmp_path)
    assert report["summary"]["views_selected"] == 0
    assert report["summary"]["dbt_multiframe_volume_candidates"] == 0


def test_geometry_membership_respects_frame_of_reference(tmp_path: Path) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        if index == 0:
            ds.SeriesDescription = "C-View"
            ds.ImageType = ["DERIVED", "PRIMARY"]
            ds.FrameOfReferenceUID = "1.2.3.7"
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize(
    "case", ["storage", "shared", "per_frame", "partial", "projection", "multi_dim"]
)
def test_structured_volume_signal(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        del ds.SeriesDescription
        if case == "storage" and index:
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
            ds.PaddleDescription = "BIOPSY"
        if case == "projection":
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_PROJ"]
            del ds.ImagePositionPatient
        if case in ("shared", "per_frame", "partial"):
            group = Dataset()
            item = Dataset()
            if case == "partial":
                item.FrameType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS"]
            else:
                item.VolumetricProperties = "VOLUME"
                item.VolumeBasedCalculationTechnique = "NONE"
            group.XRay3DFrameTypeSequence = [item]
            setattr(
                ds,
                "SharedFunctionalGroupsSequence"
                if case == "shared"
                else "PerFrameFunctionalGroupsSequence",
                [group],
            )
        if case == "multi_dim":
            dim = Dataset()
            dim.DimensionOrganizationUID = "1.2.3.5"
            other = Dataset()
            other.DimensionOrganizationUID = "1.2.3.6"
            ds.DimensionOrganizationSequence = [other, dim]
            mapping = Dataset()
            mapping.DimensionOrganizationUID = dim.DimensionOrganizationUID
            mapping.DimensionIndexPointer = 0x00209056
            ds.DimensionIndexSequence = [mapping]
            group = Dataset()
            content = Dataset()
            content.StackID = "A"
            content.InStackPositionNumber = index + 1
            group.FrameContentSequence = [content]
            ds.PerFrameFunctionalGroupsSequence = [group]
            if index:
                del ds.SeriesInstanceUID
        if index:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case == "projection"
    )


@pytest.mark.parametrize("case", ["ordinal", "addition", "private"])
def test_ambiguous_sibling_ordering(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        if case == "ordinal":
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
            ds.SeriesDescription = "TOMO + C-View"
            del ds.ImagePositionPatient
            del ds.InstanceNumber
            if not index:
                dim = Dataset()
                dim.DimensionOrganizationUID = "1.2.3.5"
                ds.DimensionOrganizationSequence = [dim]
                group = Dataset()
                content = Dataset()
                content.StackID = "A"
                content.InStackPositionNumber = 12
                group.FrameContentSequence = [content]
                ds.PerFrameFunctionalGroupsSequence = [group]
        if case == "addition":
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "ADDITION"]
            del ds.ImagePositionPatient
        if case == "private" and index:
            ds.ViewPosition = "CC"
            ds.ViewCodeSequence[0].CodingSchemeDesignator = "99VENDOR"
            ds.ViewCodeSequence[0].CodeValue = "PRIVATE_CC"
            ds.ViewCodeSequence[0].CodeMeaning = "cranio-caudal"
        if index:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case != "ordinal"
    )


@pytest.mark.parametrize("case", ["ordinal", "concat", "mixed", "scout"])
def test_partial_frame_evidence_without_organization(tmp_path: Path, case: str) -> None:
    count = 2 if case in ("ordinal", "concat") else 3
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        del ds.SeriesDescription
        if count == 2:
            ds.SeriesDescription = "TOMO + C-View"
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
            del ds.ImagePositionPatient
            del ds.InstanceNumber
            group = Dataset()
            item = Dataset()
            if case == "concat":
                item.StackID = "A"
                ds.ConcatenationUID = f"1.2.3.{index}"
            item.InStackPositionNumber = index + 12
            group.FrameContentSequence = [item]
            ds.PerFrameFunctionalGroupsSequence = [group]
        elif index == 2:
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
            ds.NumberOfFrames = 2
            ds.PixelData = ds.PixelData * 2
            if case == "scout":
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_SCOUT", "MAXIMUM"]
            else:
                ds.ImageType = ["DERIVED", "PRIMARY", "MIXED", "MIXED"]
                groups = []
                for mode in ("TOMO_SCOUT", "TOMOSYNTHESIS"):
                    group = Dataset()
                    frame = Dataset()
                    frame.FrameType = ["DERIVED", "PRIMARY", mode]
                    frame.VolumetricProperties = "VOLUME"
                    group.XRay3DFrameTypeSequence = [frame]
                    groups.append(group)
                ds.PerFrameFunctionalGroupsSequence = groups
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize(
    "case", ["partial", "TOMO_SLICE", "TOMO_RECON", "name", "addition", "orthogonal"]
)
def test_incomplete_reconstruction_evidence(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=4, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SeriesDescription = "Routine"
        if case == "partial" and index == 3:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS"]
            ds.PaddleDescription = "BIOPSY"
        if case.startswith("TOMO_"):
            ds.ImageType = ["DERIVED", "PRIMARY", case]
        if case == "name":
            ds.SeriesDescription = "TOMO + C-View"
            if index == 1:
                del ds.ImagePositionPatient
        if case == "addition":
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "ADDITION"]
        if case == "orthogonal":
            if index == 0:
                ds.SeriesDescription = "C-View"
            else:
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
                ds.ImageOrientationPatient = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
                ds.ImagePositionPatient = [float(index), 0.0, 0.0]
        if index == 3:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case in ("addition", "orthogonal")
    )


def test_both_perpendicular_stacks_are_withheld(tmp_path: Path) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=4, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index > 1:
            ds.ImageOrientationPatient = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
            ds.ImagePositionPatient = [float(index), 0.0, 0.0]
        if index in (1, 3):
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("case", ["vendor", "orthogonal", "first", "middle", "last"])
def test_stack_membership_independent_of_orientation_order(tmp_path: Path, case: str) -> None:
    count = 2 if case in ("vendor", "orthogonal") else 3
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case == "vendor":
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_SLICE", "GENERATED_2D"]
            del ds.SeriesDescription
            del ds.ImagePositionPatient
            del ds.InstanceNumber
        elif case == "orthogonal":
            del ds.ImagePositionPatient
            if index:
                ds.ImageOrientationPatient = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
        else:
            tilt = {
                "first": [0.0, -0.001, 0.001],
                "middle": [-0.001, 0.0, 0.001],
                "last": [-0.001, 0.001, 0.0],
            }[case][index]
            ds.ImageOrientationPatient = [1.0, 0.0, 0.0, 0.0, 1.0, tilt]
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case == "orthogonal"
    )


@pytest.mark.parametrize("reverse", [False, True])
def test_late_orientation_distinguishes_equal_z_coordinates(tmp_path: Path, reverse: bool) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index == 2:
            ds.ExposureStatus = "ABORTED"
            ds.ImageOrientationPatient = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
            ds.ImagePositionPatient = [0.0, 0.0, 0.0]
        else:
            del ds.ImageOrientationPatient
            ds.ImagePositionPatient = [float(1 - index if reverse else index), 0.0, 0.0]
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("case", ["malformed", "no_planes", "bt_addition", "scout"])
def test_addition_and_scout_component_positions(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(create_old_format_dbt_series(tmp_path, modality="MG")):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        del ds.SeriesDescription
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case in ("malformed", "no_planes"):
            if case == "no_planes":
                del ds.ImagePositionPatient
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "", "ADDITION"]
        if case == "bt_addition":
            ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "ADDITION"]
        if index == 2:
            ds.ExposureStatus = "ABORTED"
            if case == "scout":
                ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.7"
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_SCOUT", "MAXIMUM"]
                ds.NumberOfFrames = 2
                ds.PixelData = ds.PixelData * 2
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(
        case == "bt_addition"
    )


@pytest.mark.parametrize("case", ["mapping", "offset", "tilt", "synthetic"])
def test_partial_ordering_metadata(tmp_path: Path, case: str) -> None:
    count = 2 if case in ("mapping", "offset") else 3
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case in ("mapping", "offset"):
            ds.SeriesDescription = "C-View"
            del ds.ImagePositionPatient
            del ds.InstanceNumber
            if case == "mapping":
                mapping = Dataset()
                mapping.DimensionOrganizationUID = "1.2.3.5"
                mapping.DimensionIndexPointer = 0x00209056
                ds.DimensionIndexSequence = [mapping]
                content = Dataset()
                content.StackID = "A"
                group = Dataset()
                group.FrameContentSequence = [content]
                ds.PerFrameFunctionalGroupsSequence = [group]
                if index:
                    del ds.SeriesInstanceUID
            elif not index:
                ds.InConcatenationNumber = 2
                ds.ConcatenationFrameOffsetNumber = 50
        elif case == "tilt":
            ds.ImagePositionPatient = [[0.0, 100.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.1]][index]
            if index == 2:
                ds.ImageOrientationPatient = [1.0, 0.0, 0.0, 0.0, 1.0, -0.001]
        elif index == 2:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
            ds.ImageOrientationPatient = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
        else:
            del ds.ImageOrientationPatient
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("aborted", [1, 2])
def test_first_fragment_without_concatenation_total(tmp_path: Path, aborted: int) -> None:
    for index in (1, 2):
        ds = create_mammogram_dicom(
            mammogram_type="SYNTH" if index == 1 else "TOMO", rows=16, columns=16
        )
        ds.StudyInstanceUID = "1.2.3"
        ds.SeriesInstanceUID = "1.2.3.4"
        ds.SOPInstanceUID = f"1.2.3.4.{index}"
        ds.ConcatenationUID = "1.2.3.5"
        ds.InConcatenationNumber = index
        ds.ConcatenationFrameOffsetNumber = index - 1
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        ds.PresentationIntentType = "FOR PRESENTATION"
        if index == 1:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "GENERATED_2D"]
        if index == aborted:
            del ds.SeriesInstanceUID
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
    report = plan_mammography_collection(tmp_path)
    assert report["summary"]["views_selected"] == 0
    assert report["summary"]["dbt_multiframe_volume_candidates"] == 0


@pytest.mark.parametrize("case", ["private_first", "standard_first", "addition"])
def test_conventional_view_survives_rejected_sibling(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if case == "addition":
            ds.ImageType = (
                ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "NONE"]
                if index
                else ["DERIVED", "PRIMARY", "POST_CONTRAST", "ADDITION"]
            )
        elif index:
            ds.ViewPosition = ""
            standard = Dataset()
            standard.CodingSchemeDesignator = "SCT"
            standard.CodeValue = "399162004"
            standard.CodeMeaning = "cranio-caudal"
            private = Dataset()
            private.CodingSchemeDesignator = "99VENDOR"
            private.CodeValue = "PRIVATE_CC"
            private.CodeMeaning = standard.CodeMeaning
            ds.ViewCodeSequence = (
                [private, standard] if case == "private_first" else [standard, private]
            )
        if index:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("case", ["image", "frame", "addition", "rejected"])
def test_confirmed_stack_overrides_2d_hint(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
        dim = Dataset()
        dim.DimensionOrganizationUID = "1.2.3.5"
        ds.DimensionOrganizationSequence = [dim]
        group = Dataset()
        item = Dataset()
        item.StackID = "A"
        item.InStackPositionNumber = index + 1
        group.FrameContentSequence = [item]
        if index == 1 or case == "rejected":
            fields = [
                "DERIVED",
                "PRIMARY",
                "TOMOSYNTHESIS",
                "ADDITION" if case == "addition" else "GENERATED_2D",
            ]
            ds.ImageType = fields
            if case == "frame":
                ds.ImageType = ["DERIVED", "PRIMARY"]
                frame = Dataset()
                frame.FrameType = fields
                group.XRay3DFrameTypeSequence = [frame]
        ds.PerFrameFunctionalGroupsSequence = [group]
        if not index:
            ds.ExposureStatus = "ABORTED"
            if case == "rejected":
                del ds.SeriesInstanceUID
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("case", ["duplicate", "fragment", "different_study"])
def test_rejected_object_identity(tmp_path: Path, case: str) -> None:
    for index in (1, 2):
        ds = create_mammogram_dicom(
            mammogram_type="SYNTH" if case == "fragment" and index == 1 else "TOMO",
            rows=16,
            columns=16,
        )
        ds.StudyInstanceUID = "1.2.4" if case == "different_study" and index == 2 else "1.2.3"
        ds.SeriesInstanceUID = "1.2.3.4"
        ds.SOPInstanceUID = "1.2.3.4.1"
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        ds.PresentationIntentType = "FOR PRESENTATION"
        if case == "fragment":
            ds.SOPInstanceUID = f"1.2.3.4.{index}"
            ds.ConcatenationUID = "1.2.3.5"
            ds.SOPInstanceUIDOfConcatenationSource = "1.2.3.6"
            if index == 1:
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "ADDITION"]
            else:
                ds.InConcatenationNumber = 2
                ds.ConcatenationFrameOffsetNumber = 1
        if index == 2:
            del ds.SeriesInstanceUID
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
    summary = plan_mammography_collection(tmp_path)["summary"]
    assert summary["views_selected"] == 0
    assert summary["dbt_multiframe_volume_candidates"] == int(case == "different_study")


@pytest.mark.parametrize(
    "case", ["unlisted", "original", "missing_position", "location_only", "stale", "dbt"]
)
def test_partial_tomo_stack_evidence(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=3, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_VOLUME" if case == "unlisted" else "TOMO"]
        if index == 1 and case != "unlisted":
            ds.ImageType = ["ORIGINAL", "PRIMARY"]
        ds.FrameOfReferenceUID = "1.2.3.5"
        if case == "stale":
            ds.ImagePositionPatient = [0.0, 0.0, float(index if index != 1 else 0)]
            ds.SliceLocation = float(index)
        if case == "dbt":
            ds.ImageType = ["DERIVED", "PRIMARY", "DBT"]
        if case in ("missing_position", "location_only"):
            ds.SliceLocation = float(index)
            if index == 1:
                del ds.ImagePositionPatient
                if case == "location_only":
                    del ds.InstanceNumber
        del ds.SeriesDescription
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("case", ["duplicate_link", "procedure", "locations", "volume_hint"])
def test_incomplete_stack_corroboration(tmp_path: Path, case: str) -> None:
    count = 2 if case == "duplicate_link" else 3
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=count, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
        del ds.SeriesDescription
        del ds.InstanceNumber
        if case == "duplicate_link":
            ds.SeriesDescription = "TOMO + C-View"
            del ds.ImagePositionPatient
            if index == 0:
                ds.ImageType = ["DERIVED", "PRIMARY"]
                ds.save_as(tmp_path / "copy.dcm", enforce_file_format=True)
            else:
                del ds.SeriesInstanceUID
            ds.ConcatenationUID = "1.2.3.5"
        if case == "procedure":
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS"]
            if index != 1:
                ds.PaddleDescription = "BIOPSY"
                ds.ExposureStatus = "ABORTED"
        if case == "locations":
            del ds.ImagePositionPatient
            ds.SliceLocation = float(index)
            if index == 1:
                ds.ImageType = ["ORIGINAL", "PRIMARY"]
        if case == "volume_hint" and index == 1:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_VOLUME", "GENERATED_2D"]
        if index == count - 1:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("named_series", [False, True])
def test_named_synthetic_with_slice_locations(tmp_path: Path, named_series: bool) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=3, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        del ds.ImagePositionPatient
        del ds.InstanceNumber
        ds.SliceLocation = float(index)
        ds.SeriesDescription = "C-View" if named_series or index == 1 else "TOMO"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("unscoped", [False, True])
def test_duplicate_without_study_cannot_bridge_known_studies(
    tmp_path: Path, unscoped: bool
) -> None:
    for index in range(4):
        ds = dcmread(_write_ffdm(tmp_path / f"{index}.dcm"))
        ds.StudyInstanceUID = "1.2.3" if index == 0 else "1.2.4"
        ds.SeriesInstanceUID = f"{ds.StudyInstanceUID}.1"
        ds.SOPInstanceUID = "1.2.5" if index < 3 else "1.2.6"
        if index == 1:
            del ds.StudyInstanceUID
            if not unscoped:
                del ds.SeriesInstanceUID
        if index == 3:
            if unscoped:
                del ds.StudyInstanceUID
            ds.ImageLaterality = "R"
        if index in (0, 3):
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 1


@pytest.mark.parametrize("copied", [False, True])
def test_incomparable_stack_identifiers(tmp_path: Path, copied: bool) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        if copied:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
            ds.SeriesInstanceUID = f"1.2.3.{index}"
            ds.ImageLaterality = "R" if index else "L"
        if index or copied:
            ds.ConcatenationUID = "1.2.3.6"
        else:
            dim = Dataset()
            dim.DimensionOrganizationUID = "1.2.3.5"
            ds.DimensionOrganizationSequence = [dim]
        group = Dataset()
        item = Dataset()
        item.StackID = "A"
        item.InStackPositionNumber = 1 if copied else index + 1
        group.FrameContentSequence = [item]
        ds.PerFrameFunctionalGroupsSequence = [group]
        if index:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == int(copied)


@pytest.mark.parametrize("conflict", ["series", "side", "view"])
def test_copied_source_cannot_reject_numbered_fragments(tmp_path: Path, conflict: str) -> None:
    for index in (1, 2, 3):
        ds = create_mammogram_dicom(
            mammogram_type="TOMO" if index < 3 else "SYNTH",
            rows=16,
            columns=16,
            sop_instance_uid=f"1.2.3.{index}",
        )
        ds.SOPInstanceUIDOfConcatenationSource = "1.2.3.5"
        if index < 3:
            ds.InConcatenationNumber = index
            ds.ConcatenationUID = "1.2.3.6"
        else:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMO_2D"]
            ds.ExposureStatus = "ABORTED"
            if conflict == "series":
                ds.SeriesInstanceUID = "1.2.4"
            else:
                del ds.SeriesInstanceUID
            if conflict == "side":
                ds.ImageLaterality = "R"
            if conflict == "view":
                ds.ViewPosition = "CC"
                del ds.ViewCodeSequence
        ds.save_as(tmp_path / f"{index}.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["dbt_multiframe_volume_candidates"] == 2


@pytest.mark.parametrize("concat", [True, False])
def test_first_stack_position_with_addition(tmp_path: Path, concat: bool) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=3, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.13.1.3"
        ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "ADDITION" if not index else "NONE"]
        if concat:
            ds.ConcatenationUID = "1.2.3.6"
        elif index == 0:
            ds.ImageType = ["DERIVED", "PRIMARY", "TOMOSYNTHESIS", "GENERATED_2D"]
        group = Dataset()
        item = Dataset()
        item.StackID = "A"
        item.InStackPositionNumber = index + 1
        group.FrameContentSequence = [item]
        ds.PerFrameFunctionalGroupsSequence = [group]
        if index == 2:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("mode", ["BIOPSY", "STEREOTACTIC"])
@pytest.mark.parametrize("frame", [False, True])
def test_explicit_procedure_mode(tmp_path: Path, mode: str, frame: bool) -> None:
    path = _write_ffdm(tmp_path / "input.dcm")
    ds = dcmread(path)
    fields = ["ORIGINAL", "PRIMARY", mode]
    if frame:
        group = Dataset()
        item = Dataset()
        item.FrameType = fields
        group.FramePixelDataPropertiesSequence = [item]
        ds.PerFrameFunctionalGroupsSequence = [group]
    else:
        ds.ImageType = fields
    ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


def test_multiframe_evidence_survives_geometry_limit(tmp_path: Path) -> None:
    for index in range(151):
        ds = create_mammogram_dicom(rows=8, columns=8, sop_instance_uid=f"1.2.3.{index}")
        ds.PresentationIntentType = "FOR PRESENTATION"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.ImagePositionPatient = [float(index), 0.0, float(index == 150)]
        ds.ImageOrientationPatient = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
        if index == 0:
            ds.ImageType = ["DERIVED", "PRIMARY", "MIXED", "MAXIMUM"]
            ds.NumberOfFrames = 2
            ds.PixelData = bytes(256)
            ds.ExposureStatus = "ABORTED"
        ds.save_as(tmp_path / f"{index:03}.dcm", enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0


@pytest.mark.parametrize("case", ["multiframe", "stale_top", "organizations"])
def test_stack_position_sources(tmp_path: Path, case: str) -> None:
    for index, path in enumerate(
        create_old_format_dbt_series(tmp_path, frame_count=2, modality="MG")
    ):
        ds = dcmread(path)
        ds.SOPClassUID = "1.2.840.10008.5.1.4.1.1.1.2"
        ds.ImageType = ["DERIVED", "PRIMARY"]
        ds.SeriesDescription = "TOMO"
        ds.ImagePositionPatient = [0.0, 0.0, float(index if case == "organizations" else 0)]
        del ds.InstanceNumber
        if case == "stale_top" and index:
            group = Dataset()
            plane = Dataset()
            plane.ImagePositionPatient = [0.0, 0.0, 1.0]
            group.PlanePositionSequence = [plane]
            ds.PerFrameFunctionalGroupsSequence = [group]
        if case == "organizations":
            dim = Dataset()
            dim.DimensionOrganizationUID = f"1.2.3.{index}"
            ds.DimensionOrganizationSequence = [dim]
        if case != "stale_top":
            groups = []
            if case == "multiframe" and index:
                ds.NumberOfFrames = 2
                ds.PixelData = ds.PixelData * 2
                ds.ImageType = ["DERIVED", "PRIMARY", "TOMO"]
            for ordinal in range(int(getattr(ds, "NumberOfFrames", 1))):
                group = Dataset()
                item = Dataset()
                item.StackID = "A"
                item.InStackPositionNumber = index + ordinal + 1
                group.FrameContentSequence = [item]
                groups.append(group)
            ds.PerFrameFunctionalGroupsSequence = groups
        if index:
            ds.ExposureStatus = "ABORTED"
        ds.save_as(path, enforce_file_format=True)
    assert plan_mammography_collection(tmp_path)["summary"]["views_selected"] == 0
