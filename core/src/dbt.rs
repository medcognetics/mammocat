//! DBT slice-series scanning and conversion.

use crate::dicom_files::RecursiveFileInventory;
use crate::error::{MammocatError, Result};
use crate::extraction::parse_view_position;
use crate::extraction::tags::PIXEL_DATA_TAG;
use crate::selection::MammogramRecord;
use crate::types::ViewPosition;
use dicom::parser::dataset::lazy_read::LazyDataSetReader;
use dicom::parser::dataset::LazyDataToken;
use dicom::parser::stateful::decode::StatefulDecode;
use dicom::transfer_syntax::{TransferSyntaxIndex, TransferSyntaxRegistry};
use dicom_core::value::{DataSetSequence, PrimitiveValue};
use dicom_core::{DataElement, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{
    DicomAttribute, DicomObject, FileDicomObject, FileMetaTable, FileMetaTableBuilder,
    InMemDicomObject, OpenFileOptions,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// SOP Class UID for Breast Tomosynthesis Image Storage.
pub const BREAST_TOMOSYNTHESIS_SOP_CLASS_UID: &str = uids::BREAST_TOMOSYNTHESIS_IMAGE_STORAGE;

const SUPPORTED_TRANSFER_SYNTAXES: &[&str] = &[
    uids::EXPLICIT_VR_LITTLE_ENDIAN,
    uids::IMPLICIT_VR_LITTLE_ENDIAN,
];

const CONVENTIONAL_MAMMOGRAPHY_SOP_CLASS_UIDS: &[&str] = &[
    uids::DIGITAL_MAMMOGRAPHY_X_RAY_IMAGE_STORAGE_FOR_PRESENTATION,
    uids::DIGITAL_MAMMOGRAPHY_X_RAY_IMAGE_STORAGE_FOR_PROCESSING,
    uids::BREAST_PROJECTION_X_RAY_IMAGE_STORAGE_FOR_PRESENTATION,
    uids::BREAST_PROJECTION_X_RAY_IMAGE_STORAGE_FOR_PROCESSING,
];

/// Scan options for DBT study detection.
#[derive(Debug, Clone, Default)]
pub struct DbtScanOptions;

/// Conversion options for DBT study conversion.
#[derive(Debug, Clone, Default)]
pub struct DbtConvertOptions {
    pub dry_run: bool,
    pub force: bool,
}

/// Summary counts for a DBT scan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtScanSummary {
    pub total_files: usize,
    pub dicom_files: usize,
    pub conversion_needed_series: usize,
    pub already_multiframe_dbt_series: usize,
    pub copy_through_files: usize,
    pub unsupported_series: usize,
    pub skipped_files: usize,
}

/// Summary counts for a DBT conversion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtConvertSummary {
    pub total_files: usize,
    pub dicom_files: usize,
    pub conversion_needed_series: usize,
    pub converted_series: usize,
    pub copied_files: usize,
    pub unsupported_series: usize,
    pub skipped_files: usize,
}

/// Scan report for DBT conversion readiness.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtScanReport {
    pub input_path: String,
    pub summary: DbtScanSummary,
    pub conversion_needed_series: Vec<DbtSeriesFinding>,
    pub already_multiframe_dbt_series: Vec<DbtSeriesFinding>,
    pub copy_through_files: Vec<DbtFileFinding>,
    pub unsupported_series: Vec<DbtUnsupportedSeries>,
    pub skipped_files: Vec<DbtSkippedFile>,
    pub warnings: Vec<String>,
}

/// Conversion report for DBT study conversion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtConvertReport {
    pub input_path: String,
    pub output_path: String,
    pub dry_run: bool,
    pub summary: DbtConvertSummary,
    pub converted_series: Vec<DbtConvertedSeries>,
    pub copied_files: Vec<DbtCopiedFile>,
    pub unsupported_series: Vec<DbtUnsupportedSeries>,
    pub skipped_files: Vec<DbtSkippedFile>,
    pub warnings: Vec<String>,
}

/// Series-level finding from a DBT scan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtSeriesFinding {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub source_paths: Vec<String>,
    pub relative_parent: String,
    pub frame_count: usize,
    pub laterality: String,
    pub view_position: String,
    pub source_modality: String,
    pub series_description: Option<String>,
}

/// Single-file finding copied through during conversion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtFileFinding {
    pub source_path: String,
    pub relative_path: String,
    pub modality: Option<String>,
    pub sop_class_uid: Option<String>,
    pub series_instance_uid: Option<String>,
}

/// Unsupported series details.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtUnsupportedSeries {
    pub study_instance_uid: Option<String>,
    pub series_instance_uid: Option<String>,
    pub source_paths: Vec<String>,
    pub reason: String,
}

/// Non-DICOM or unreadable file details.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtSkippedFile {
    pub path: String,
    pub reason: String,
}

/// Converted series output details.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtConvertedSeries {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub output_path: String,
    pub frame_count: usize,
    pub source_paths: Vec<String>,
}

/// Copied file output details.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbtCopiedFile {
    pub source_path: String,
    pub output_path: String,
}

#[derive(Debug, Clone)]
struct PlannedCopy {
    source_path: PathBuf,
    output_path: PathBuf,
    report: DbtCopiedFile,
}

#[derive(Debug)]
struct StagingDirectory {
    root: PathBuf,
    output_root: PathBuf,
    output_root_existed: bool,
}

#[derive(Debug)]
struct CommittedOutput {
    final_path: PathBuf,
    backup_path: Option<PathBuf>,
}

impl StagingDirectory {
    fn create(output_root: &Path) -> Result<Self> {
        let output_root_existed = output_root.exists();
        let staging_parent = if output_root_existed {
            if !output_root.is_dir() {
                return Err(MammocatError::IoError(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{} is not a directory", output_root.display()),
                )));
            }
            output_root
        } else {
            let parent = output_root
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            fs::create_dir_all(parent)?;
            parent
        };
        let root = staging_parent.join(format!(".mammocat-staging-{}", Uuid::new_v4().simple()));
        fs::create_dir(&root)?;
        fs::create_dir(root.join("outputs"))?;
        Ok(Self {
            root,
            output_root: output_root.to_path_buf(),
            output_root_existed,
        })
    }

    fn staged_output_path(&self, final_path: &Path) -> Result<PathBuf> {
        let relative_path = final_path.strip_prefix(&self.output_root).map_err(|_| {
            MammocatError::ExtractionError(format!(
                "planned output {} is outside destination {}",
                final_path.display(),
                self.output_root.display()
            ))
        })?;
        Ok(self.root.join("outputs").join(relative_path))
    }

    fn backup_path(&self, final_path: &Path) -> Result<PathBuf> {
        let relative_path = final_path.strip_prefix(&self.output_root).map_err(|_| {
            MammocatError::ExtractionError(format!(
                "planned output {} is outside destination {}",
                final_path.display(),
                self.output_root.display()
            ))
        })?;
        Ok(self.root.join("backups").join(relative_path))
    }

    fn commit(&self, final_paths: &[PathBuf]) -> Result<()> {
        let mut committed = Vec::with_capacity(final_paths.len());
        for final_path in final_paths {
            if let Err(error) = self.commit_one(final_path, &mut committed) {
                let rollback_result = self.rollback(&committed);
                return match rollback_result {
                    Ok(()) => Err(error),
                    Err(rollback_error) => Err(MammocatError::ExtractionError(format!(
                        "failed to commit staged outputs: {error}; rollback also failed: {rollback_error}"
                    ))),
                };
            }
        }
        Ok(())
    }

    fn commit_one(&self, final_path: &Path, committed: &mut Vec<CommittedOutput>) -> Result<()> {
        let staged_path = self.staged_output_path(final_path)?;
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let backup_path = if final_path.exists() {
            let backup_path = self.backup_path(final_path)?;
            if let Some(parent) = backup_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(final_path, &backup_path)?;
            Some(backup_path)
        } else {
            None
        };

        if let Err(error) = fs::rename(&staged_path, final_path) {
            if let Some(backup_path) = &backup_path {
                fs::rename(backup_path, final_path)?;
            }
            return Err(error.into());
        }

        committed.push(CommittedOutput {
            final_path: final_path.to_path_buf(),
            backup_path,
        });
        Ok(())
    }

    fn rollback(&self, committed: &[CommittedOutput]) -> Result<()> {
        for output in committed.iter().rev() {
            if output.final_path.exists() {
                fs::remove_file(&output.final_path)?;
            }
            if let Some(backup_path) = &output.backup_path {
                fs::rename(backup_path, &output.final_path)?;
            }
            self.remove_empty_output_directories(&output.final_path);
        }
        Ok(())
    }

    fn remove_empty_output_directories(&self, final_path: &Path) {
        let mut current = final_path.parent();
        while let Some(directory) = current {
            if !directory.starts_with(&self.output_root) {
                break;
            }
            if directory == self.output_root && self.output_root_existed {
                break;
            }
            let is_output_root = directory == self.output_root;
            if fs::remove_dir(directory).is_err() || is_output_root {
                break;
            }
            current = directory.parent();
        }
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DicomFileInfo {
    volumetric: bool,
    split_part: bool,
    concatenation: [Option<String>; 2],
    excluded_acquisition: bool,
    exclusion: Option<&'static str>,
    resolved_view: Option<ViewPosition>,
    resolved_side: Option<crate::types::Laterality>,
    structured_2d: bool,
    inferred_2d: bool,
    dbt_slice: bool,
    relative_path: PathBuf,
    study_instance_uid: Option<String>,
    series_instance_uid: Option<String>,
    sop_class_uid: Option<String>,
    transfer_syntax_uid: Option<String>,
    modality: Option<String>,
    number_of_frames: Option<i32>,
    instance_number: Option<i32>,
    slice_location: Option<f64>,
    image_position_z: Option<f64>,
    rows: Option<u16>,
    columns: Option<u16>,
    samples_per_pixel: Option<u16>,
    photometric_interpretation: Option<String>,
    bits_allocated: Option<u16>,
    bits_stored: Option<u16>,
    high_bit: Option<u16>,
    pixel_representation: Option<u16>,
    image_laterality: Option<String>,
    laterality: Option<String>,
    view_position: Option<String>,
    series_description: Option<String>,
    image_type: Vec<String>,
    frame_type: Vec<String>,
    contrast_addition: bool,
    plane_positions: [Option<PlanePosition>; 3],
    orientation: Option<[f64; 3]>,
    reference_uid: Option<String>,
    sop_uid: Option<String>,
    meta_class: Option<String>,
    frame_stacks: Vec<(String, String)>,
    stack_position: Option<i32>,
}

pub(crate) struct DbtPlanningScan {
    pub report: Option<DbtScanReport>,
    pub records: Vec<MammogramRecord>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SeriesKey {
    study_instance_uid: String,
    series_instance_uid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Geometry {
    rows: u16,
    columns: u16,
    samples_per_pixel: u16,
    photometric_interpretation: String,
    bits_allocated: u16,
    bits_stored: u16,
    high_bit: u16,
    pixel_representation: u16,
}

#[derive(Debug, Clone)]
struct DbtSharedFunctionalMetadata {
    pixel_spacing: Vec<String>,
    slice_thickness: String,
    image_orientation: Vec<String>,
    frame_of_reference_uid: String,
    window_center: Vec<String>,
    window_width: Vec<String>,
    anatomic_region_sequence: DataElement<InMemDicomObject>,
    anatomic_region_signature: Vec<CodeSequenceSignature>,
    view_code_sequence: DataElement<InMemDicomObject>,
    view_code_signature: Vec<CodeSequenceSignature>,
    frame_laterality: String,
    breast_implant_present: String,
    burned_in_annotation: String,
    lossy_image_compression: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodeSequenceSignature {
    code_value: Option<String>,
    coding_scheme_designator: Option<String>,
    code_meaning: Option<String>,
    nested: Vec<CodeSequenceSignature>,
}

#[derive(Debug, Clone)]
struct DbtSourceFrameMetadata {
    image_position: Vec<String>,
    source_sop_class_uid: String,
    source_sop_instance_uid: String,
}

#[derive(Debug, Clone)]
struct PixelDataRange {
    path: PathBuf,
    offset: u64,
    length: u64,
}

/// Recursively scan an input directory for old-format DBT series.
pub fn scan_dbt_study(input: impl AsRef<Path>, _options: DbtScanOptions) -> Result<DbtScanReport> {
    let input = input.as_ref();
    if !input.is_dir() {
        return Err(MammocatError::IoError(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} is not a directory", input.display()),
        )));
    }

    let files = collect_files(input)?;
    scan_dbt_study_from_files(input, files)
}

pub(crate) fn scan_dbt_study_from_files(
    input: &Path,
    files: Vec<PathBuf>,
) -> Result<DbtScanReport> {
    let total_files = files.len();
    scan_dbt_study_from_file_parts(input, files, total_files, Vec::new())
}

pub(crate) fn scan_dbt_study_for_planning(
    input: &Path,
    inventory: &RecursiveFileInventory,
    record_errors_as_warnings: bool,
    include_dbt: bool,
) -> Result<DbtPlanningScan> {
    let mut skipped_files: Vec<DbtSkippedFile> = inventory
        .dbt_skipped_files
        .iter()
        .map(|path| DbtSkippedFile {
            path: path.display().to_string(),
            reason: "not a readable DICOM file: missing DICM magic bytes".to_string(),
        })
        .collect();
    let mut dicom_infos = Vec::with_capacity(inventory.dbt_files.len());
    let mut records = Vec::with_capacity(inventory.dicom_files.len());
    let mut warnings = Vec::new();

    for path in &inventory.dbt_files {
        if inventory.dicom_files.binary_search(path).is_ok() {
            match read_dicom_info_with_record(input, path, record_errors_as_warnings) {
                Ok((info, record_result)) => {
                    dicom_infos.push(info);
                    if let Some(record_result) = record_result {
                        match record_result {
                            Ok(record) => records.push(record),
                            Err(error) => {
                                warnings.push(format!("skipping {}: {error}", path.display()))
                            }
                        }
                    }
                }
                Err(reason) => {
                    warnings.push(format!("skipping {}: {reason}", path.display()));
                    skipped_files.push(DbtSkippedFile {
                        path: path.display().to_string(),
                        reason,
                    });
                }
            }
        } else {
            match read_dicom_info(input, path, true) {
                Ok(info) => dicom_infos.push(info),
                Err(reason) => skipped_files.push(DbtSkippedFile {
                    path: path.display().to_string(),
                    reason,
                }),
            }
        }
    }

    // Never compose a partial stack or reintroduce a rejected series via
    // volume fallback. Keep standalone DBT conversion independent of planning.
    // A Series Instance UID identifies the series even if an endpoint
    // slice lacks its Study Instance UID.
    let (blocked, blocked_paths) = selection_exclusions(&dicom_infos);
    dicom_infos.retain(|info| {
        let reason = blocked.get(&info.relative_path);
        if let Some(reason) = reason {
            skipped_files.push(DbtSkippedFile {
                path: relative_string(&info.relative_path),
                reason: format!("series contains ineligible acquisition: {reason}"),
            });
            return false;
        }
        true
    });
    records.retain(|record| {
        let path = record
            .file_path
            .strip_prefix(input)
            .unwrap_or(&record.file_path);
        if blocked_paths.contains(path) {
            warnings.push(format!("skipping {}: incomplete DBT stack", path.display()));
            return false;
        }
        true
    });
    let report = include_dbt
        .then(|| {
            build_dbt_scan_report(input, inventory.all_files.len(), dicom_infos, skipped_files)
        })
        .transpose()?;

    Ok(DbtPlanningScan {
        report,
        records,
        warnings,
    })
}

fn scan_dbt_study_from_file_parts(
    input: &Path,
    files: Vec<PathBuf>,
    total_files: usize,
    mut skipped_files: Vec<DbtSkippedFile>,
) -> Result<DbtScanReport> {
    let mut dicom_infos = Vec::with_capacity(files.len());

    for path in files {
        match read_dicom_info(input, &path, false) {
            Ok(info) => dicom_infos.push(info),
            Err(reason) => skipped_files.push(DbtSkippedFile {
                path: path.display().to_string(),
                reason,
            }),
        }
    }

    build_dbt_scan_report(input, total_files, dicom_infos, skipped_files)
}

fn build_dbt_scan_report(
    input: &Path,
    total_files: usize,
    dicom_infos: Vec<DicomFileInfo>,
    mut skipped_files: Vec<DbtSkippedFile>,
) -> Result<DbtScanReport> {
    let dicom_files = dicom_infos.len();
    let mut grouped: BTreeMap<SeriesKey, Vec<DicomFileInfo>> = BTreeMap::new();
    let mut unsupported_series = Vec::new();
    let mut copy_through_files = Vec::new();

    for info in dicom_infos {
        match (&info.study_instance_uid, &info.series_instance_uid) {
            (Some(study), Some(series)) => grouped
                .entry(SeriesKey {
                    study_instance_uid: study.clone(),
                    series_instance_uid: series.clone(),
                })
                .or_default()
                .push(info),
            _ => unsupported_series.push(DbtUnsupportedSeries {
                study_instance_uid: info.study_instance_uid.clone(),
                series_instance_uid: info.series_instance_uid.clone(),
                source_paths: vec![relative_string(&info.relative_path)],
                reason: "missing StudyInstanceUID or SeriesInstanceUID".to_string(),
            }),
        }
    }

    let mut conversion_needed_series = Vec::new();
    let mut already_multiframe_dbt_series = Vec::new();

    for (key, mut items) in grouped {
        items.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        if items.len() == 1 {
            let info = items.remove(0);
            if is_multiframe_dbt(&info) {
                already_multiframe_dbt_series.push(series_finding_from_single(&key, &info));
            } else {
                copy_through_files.push(file_finding(&info));
            }
            continue;
        }

        if items.iter().all(is_multiframe_dbt) {
            already_multiframe_dbt_series.push(series_finding_from_multiframe_group(&key, &items));
            continue;
        }

        if !has_dbt_evidence(&items) {
            if items.iter().all(is_clearly_conventional_mammography) {
                copy_through_files.extend(items.iter().map(file_finding));
            } else {
                unsupported_series.push(DbtUnsupportedSeries {
                    study_instance_uid: Some(key.study_instance_uid),
                    series_instance_uid: Some(key.series_instance_uid),
                    source_paths: items
                        .iter()
                        .map(|i| relative_string(&i.relative_path))
                        .collect(),
                    reason: "multi-file series has no DBT evidence and is not a recognized conventional mammography series".to_string(),
                });
            }
            continue;
        }

        if items.iter().any(is_clearly_conventional_mammography) {
            unsupported_series.push(DbtUnsupportedSeries {
                study_instance_uid: Some(key.study_instance_uid),
                series_instance_uid: Some(key.series_instance_uid),
                source_paths: items
                    .iter()
                    .map(|i| relative_string(&i.relative_path))
                    .collect(),
                reason: "mixed DBT and conventional mammography evidence".to_string(),
            });
            continue;
        }

        match validate_old_format_dbt_series(&key, items) {
            Ok(finding) => conversion_needed_series.push(finding),
            Err(unsupported) => unsupported_series.push(unsupported),
        }
    }

    conversion_needed_series.sort_by(|a, b| a.series_instance_uid.cmp(&b.series_instance_uid));
    already_multiframe_dbt_series.sort_by(|a, b| a.series_instance_uid.cmp(&b.series_instance_uid));
    copy_through_files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    unsupported_series.sort_by(|a, b| a.source_paths.cmp(&b.source_paths));
    skipped_files.sort_by(|a, b| a.path.cmp(&b.path));

    let summary = DbtScanSummary {
        total_files,
        dicom_files,
        conversion_needed_series: conversion_needed_series.len(),
        already_multiframe_dbt_series: already_multiframe_dbt_series.len(),
        copy_through_files: copy_through_files.len(),
        unsupported_series: unsupported_series.len(),
        skipped_files: skipped_files.len(),
    };

    Ok(DbtScanReport {
        input_path: input.display().to_string(),
        summary,
        conversion_needed_series,
        already_multiframe_dbt_series,
        copy_through_files,
        unsupported_series,
        skipped_files,
        warnings: Vec::new(),
    })
}

/// Convert old-format DBT series and copy through non-converted DICOMs.
pub fn convert_dbt_study(
    input: impl AsRef<Path>,
    output: impl AsRef<Path>,
    options: DbtConvertOptions,
) -> Result<DbtConvertReport> {
    let input = input.as_ref();
    let output = output.as_ref();
    let scan = scan_dbt_study(input, DbtScanOptions)?;

    if !options.dry_run && !scan.unsupported_series.is_empty() {
        return Err(MammocatError::ExtractionError(format!(
            "cannot convert study with {} unsupported series; run check for details",
            scan.unsupported_series.len()
        )));
    }

    let mut converted_series = Vec::new();
    let mut planned_copies = Vec::new();

    for series in &scan.conversion_needed_series {
        let output_path = series_output_path(output, series);
        converted_series.push(DbtConvertedSeries {
            study_instance_uid: series.study_instance_uid.clone(),
            series_instance_uid: series.series_instance_uid.clone(),
            output_path: output_path.display().to_string(),
            frame_count: series.frame_count,
            source_paths: series.source_paths.clone(),
        });
    }

    for file in &scan.copy_through_files {
        planned_copies.push(plan_copy_file(
            input,
            output,
            &file.source_path,
            &file.relative_path,
        ));
    }

    for series in &scan.already_multiframe_dbt_series {
        for source in &series.source_paths {
            planned_copies.push(plan_copy_file(input, output, source, source));
        }
    }

    let copied_files = planned_copies
        .iter()
        .map(|planned| planned.report.clone())
        .collect::<Vec<_>>();

    if !options.dry_run {
        preflight_output_paths(&converted_series, &planned_copies, options.force)?;
        let staging = StagingDirectory::create(output)?;
        let mut final_paths = Vec::with_capacity(converted_series.len() + planned_copies.len());
        for (series, converted) in scan.conversion_needed_series.iter().zip(&converted_series) {
            let final_path = Path::new(&converted.output_path);
            let staged_path = staging.staged_output_path(final_path)?;
            combine_series(input, series, &staged_path)?;
            final_paths.push(final_path.to_path_buf());
        }
        for planned in &planned_copies {
            let staged_path = staging.staged_output_path(&planned.output_path)?;
            copy_file_atomic(&planned.source_path, &staged_path)?;
            final_paths.push(planned.output_path.clone());
        }
        staging.commit(&final_paths)?;
    }

    let summary = DbtConvertSummary {
        total_files: scan.summary.total_files,
        dicom_files: scan.summary.dicom_files,
        conversion_needed_series: scan.summary.conversion_needed_series,
        converted_series: converted_series.len(),
        copied_files: copied_files.len(),
        unsupported_series: scan.unsupported_series.len(),
        skipped_files: scan.skipped_files.len(),
    };

    Ok(DbtConvertReport {
        input_path: input.display().to_string(),
        output_path: output.display().to_string(),
        dry_run: options.dry_run,
        summary,
        converted_series,
        copied_files,
        unsupported_series: scan.unsupported_series,
        skipped_files: scan.skipped_files,
        warnings: scan.warnings,
    })
}

/// Convert one validated old-format DBT series into a multiframe DICOM.
///
/// The `series` value should come from [`scan_dbt_study`]. This writes only the
/// requested series and does not copy through unrelated study files.
pub fn write_combined_dbt_series(
    input: impl AsRef<Path>,
    series: &DbtSeriesFinding,
    output_path: impl AsRef<Path>,
) -> Result<DbtConvertedSeries> {
    let input = input.as_ref();
    let output_path = output_path.as_ref();
    ensure_can_write(output_path, false)?;
    combine_series(input, series, output_path)?;
    Ok(DbtConvertedSeries {
        study_instance_uid: series.study_instance_uid.clone(),
        series_instance_uid: series.series_instance_uid.clone(),
        output_path: output_path.display().to_string(),
        frame_count: series.frame_count,
        source_paths: series.source_paths.clone(),
    })
}

fn collect_files(input: &Path) -> Result<Vec<PathBuf>> {
    fn visit(path: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if is_dir(&file_type, &path) {
                visit(&path, files)?;
            } else if is_file(&file_type, &path) {
                files.push(path);
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    visit(input, &mut files)?;
    files.sort();
    Ok(files)
}

fn is_dir(file_type: &std::fs::FileType, path: &Path) -> bool {
    file_type.is_dir() || (file_type.is_symlink() && path.is_dir())
}

fn is_file(file_type: &std::fs::FileType, path: &Path) -> bool {
    file_type.is_file() || (file_type.is_symlink() && path.is_file())
}

/// Keep header evidence from rejected inputs until the entire batch is known.
/// Use a distinct path or identifier per input, then remove blocked paths before ranking.
#[derive(Default)]
pub struct SelectionBatch {
    pub(crate) infos: Vec<DicomFileInfo>,
}

impl SelectionBatch {
    /// Scan extra DICOM headers for exclusions without admitting them as candidates.
    pub fn directory(root: &Path, recursive: bool) -> std::io::Result<(Self, Vec<PathBuf>)> {
        let inventory = crate::dicom_files::collect_file_inventory(root, recursive)?;
        let mut batch = Self::default();
        for path in inventory.dbt_files {
            if inventory.dicom_files.binary_search(&path).is_err() {
                let _ = batch.read_file(&path, path.clone());
            }
        }
        Ok((batch, inventory.dicom_files))
    }

    pub fn read_file(&mut self, path: &Path, id: PathBuf) -> Result<MammogramRecord> {
        let dcm = OpenFileOptions::new()
            .read_until(PIXEL_DATA_TAG)
            .open_file(path)?;
        self.add(id, &dcm)
    }

    pub fn read_bytes(&mut self, bytes: &[u8], id: PathBuf) -> Result<MammogramRecord> {
        let dcm = OpenFileOptions::new()
            .read_until(PIXEL_DATA_TAG)
            .from_reader(std::io::Cursor::new(bytes))?;
        self.add(id, &dcm)
    }

    pub(crate) fn add(
        &mut self,
        id: PathBuf,
        dcm: &FileDicomObject<InMemDicomObject>,
    ) -> Result<MammogramRecord> {
        let mut info = dicom_info_from_file(Path::new(""), &id, dcm);
        let metadata = planning_metadata(&mut info, dcm);
        let reason = info.exclusion;
        self.infos.push(info);
        MammogramRecord::from_dicom_with_metadata(id, dcm, metadata?, reason)
    }

    pub fn blocked_paths(&self) -> BTreeSet<PathBuf> {
        selection_exclusions(&self.infos).1
    }
}

pub(crate) fn validation_info(
    path: &Path,
    dcm: &FileDicomObject<InMemDicomObject>,
    metadata: Option<&crate::MammogramMetadata>,
) -> DicomFileInfo {
    let mut info = dicom_info_from_file(Path::new(""), path, dcm);
    set_selection_info(&mut info, dcm, metadata);
    info
}

fn planning_metadata(
    info: &mut DicomFileInfo,
    dcm: &FileDicomObject<InMemDicomObject>,
) -> Result<crate::MammogramMetadata> {
    let metadata = crate::MammogramExtractor::extract_file(dcm);
    set_selection_info(info, dcm, metadata.as_ref().ok());
    metadata
}

// Stack IDs have meaning only within their dimension organization.
fn dimension_organization(dcm: &InMemDicomObject) -> Option<String> {
    let organizations = dcm
        .element(tags::DIMENSION_ORGANIZATION_SEQUENCE)
        .ok()
        .and_then(|e| e.items())
        .unwrap_or_default();
    let uid = if let [organization] = organizations {
        get_string(organization, tags::DIMENSION_ORGANIZATION_UID)?
    } else {
        let mapped: BTreeSet<_> = dcm
            .element(tags::DIMENSION_INDEX_SEQUENCE)
            .ok()?
            .items()?
            .iter()
            .filter_map(|item| {
                let pointer = item
                    .element(tags::DIMENSION_INDEX_POINTER)
                    .ok()?
                    .value()
                    .to_tag()
                    .ok()?;
                if !matches!(pointer, tags::STACK_ID | tags::IN_STACK_POSITION_NUMBER) {
                    return None;
                }
                get_string(item, tags::DIMENSION_ORGANIZATION_UID)
            })
            .collect();
        if mapped.len() != 1 {
            return None;
        }
        let uid = mapped.into_iter().next()?;
        (organizations.is_empty()
            || organizations.iter().any(|item| {
                get_string(item, tags::DIMENSION_ORGANIZATION_UID).as_ref() == Some(&uid)
            }))
        .then_some(uid)?
    };
    Some(uid)
}

fn collect_frame_stacks(info: &mut DicomFileInfo, dcm: &InMemDicomObject) {
    // Concatenation UIDs already link split objects separately. They
    // cannot establish a conflicting dimension organization.
    let scope = dimension_organization(dcm);
    let mut stacks = BTreeSet::new();
    for tag in [
        tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
        tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
    ] {
        for group in dcm
            .element(tag)
            .ok()
            .and_then(|e| e.items())
            .unwrap_or_default()
        {
            for item in group
                .element(tags::FRAME_CONTENT_SEQUENCE)
                .ok()
                .and_then(|e| e.items())
                .unwrap_or_default()
            {
                let position = get_i32(item, tags::IN_STACK_POSITION_NUMBER).filter(|p| *p > 0);
                info.stack_position = info.stack_position.max(position);
                if let (Some(org), Some(stack)) = (&scope, get_string(item, tags::STACK_ID)) {
                    stacks.insert((org.clone(), stack));
                }
            }
        }
    }
    info.frame_stacks = stacks.into_iter().collect();
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PlanePosition {
    normal: Option<[f64; 3]>,
    point: [f64; 3],
}

impl PlanePosition {
    fn separated(self, other: Self) -> bool {
        // Only compare parallel planes. In-plane displacement is not slice spacing.
        let (Some(normal), Some(other_normal)) =
            (self.normal.or(other.normal), other.normal.or(self.normal))
        else {
            return self.point[2] != other.point[2];
        };
        let dot = normal
            .iter()
            .zip(other_normal)
            .map(|(x, y)| x * y)
            .sum::<f64>();
        let distance = |n: [f64; 3]| {
            (0..3)
                .map(|i| (self.point[i] - other.point[i]) * n[i])
                .sum::<f64>()
                .abs()
        };
        dot.abs() > 1.0 - 1e-6 && distance(normal).min(distance(other_normal)) > 1e-6
    }
}

fn collect_plane_coordinates(info: &mut DicomFileInfo, dcm: &InMemDicomObject) {
    fn values<const N: usize>(item: &InMemDicomObject, tag: Tag) -> Option<[f64; N]> {
        let data: [f64; N] = item
            .element(tag)
            .ok()?
            .to_multi_float64()
            .ok()?
            .try_into()
            .ok()?;
        data.iter().all(|v| v.is_finite()).then_some(data)
    }
    let groups = [
        tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
        tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
    ];
    let normal = |item: &InMemDicomObject| {
        let [a, b, c, d, e, f] = values::<6>(item, tags::IMAGE_ORIENTATION_PATIENT)?;
        let cross = [b * f - c * e, c * d - a * f, a * e - b * d];
        let norm = cross.iter().map(|x| x * x).sum::<f64>().sqrt();
        (norm.is_finite() && norm >= 1e-6).then(|| cross.map(|x| x / norm))
    };
    let nested = |tag, sequence| {
        dcm.element(tag)
            .ok()
            .and_then(|e| e.items())
            .unwrap_or_default()
            .iter()
            .flat_map(move |group| {
                group
                    .element(sequence)
                    .ok()
                    .and_then(|e| e.items())
                    .unwrap_or_default()
            })
    };
    let top = normal(dcm);
    let [per_frame, shared] =
        groups.map(|tag| nested(tag, tags::PLANE_ORIENTATION_SEQUENCE).find_map(normal));
    let point = |item: &InMemDicomObject| values::<3>(item, tags::IMAGE_POSITION_PATIENT);
    let [frame_point, shared_point] =
        groups.map(|tag| nested(tag, tags::PLANE_POSITION_SEQUENCE).find_map(point));
    info.plane_positions = [
        (point(dcm), top.or(per_frame).or(shared)),
        (frame_point, per_frame.or(shared).or(top)),
        (shared_point, shared.or(per_frame).or(top)),
    ]
    .map(|(point, normal)| point.map(|point| PlanePosition { normal, point }));
    let mut directions = info
        .plane_positions
        .iter()
        .flatten()
        .filter_map(|p| p.normal);
    info.orientation = directions
        .next()
        .or(per_frame)
        .or(shared)
        .or(top)
        .filter(|n| directions.all(|v| parallel(*n, v)));
}

fn parallel(a: [f64; 3], b: [f64; 3]) -> bool {
    a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>().abs() > 1.0 - 1e-6
}

fn set_selection_info(
    info: &mut DicomFileInfo,
    dcm: &FileDicomObject<InMemDicomObject>,
    metadata: Option<&crate::MammogramMetadata>,
) {
    if let Some(m) = metadata {
        info.dbt_slice = m.dbt_object_kind == crate::types::DbtObjectKind::Slice;
        info.structured_2d = m.mammogram_type == crate::types::MammogramType::DbtMip;
        info.inferred_2d =
            crate::extraction::mammo_type::is_synth_2d_from_tomosynthesis(dcm, &m.image_type);
    }
    // Preserve frame-level markers for selection without changing conversion metadata.
    // Check the original field positions in each item, including empty values.
    let conventional = selection_class(info)
        .as_deref()
        .is_some_and(|uid| CONVENTIONAL_MAMMOGRAPHY_SOP_CLASS_UIDS.contains(&uid));
    let addition = |item: &InMemDicomObject, tag: Tag| {
        item.element(tag)
            .ok()
            .and_then(|e| e.to_multi_str().ok())
            .is_some_and(|fields| {
                let mut parts = fields.iter().flat_map(|s| s.split('\\')).skip(2);
                parts.next().is_some_and(|v| {
                    v.trim().eq_ignore_ascii_case("TOMOSYNTHESIS")
                        || (v.trim().eq_ignore_ascii_case("POST_CONTRAST") && conventional)
                }) && parts
                    .next()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("ADDITION"))
            })
    };
    info.contrast_addition = addition(dcm, tags::IMAGE_TYPE);
    collect_frame_stacks(info, dcm);
    if info.number_of_frames.unwrap_or(1) == 1 {
        collect_plane_coordinates(info, dcm);
    }
    for item in crate::extraction::acquisition::frame_types(dcm) {
        info.contrast_addition |= addition(item, tags::FRAME_TYPE);
        info.volumetric |= string_eq(&get_string(item, tags::VOLUMETRIC_PROPERTIES), "VOLUME");

        info.frame_type
            .extend(get_multi_string(item, tags::FRAME_TYPE));
    }
    // Use only agreement between structured side fields for separation.
    // A non-MG endpoint can supply this evidence even if extraction fails.
    let frame_sides = [
        tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
        tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
    ]
    .into_iter()
    .flat_map(|tag| {
        dcm.element(tag)
            .ok()
            .and_then(|e| e.items())
            .unwrap_or_default()
    })
    .flat_map(|group| {
        group
            .element(tags::FRAME_ANATOMY_SEQUENCE)
            .ok()
            .and_then(|e| e.items())
            .unwrap_or_default()
    })
    .filter_map(|item| get_string(item, tags::FRAME_LATERALITY));
    let mut sides = [info.image_laterality.clone(), info.laterality.clone()]
        .into_iter()
        .flatten()
        .chain(frame_sides)
        .filter(|value| !value.trim().is_empty())
        .map(|value| crate::registry::parse_laterality_value(&value));
    info.resolved_side = sides
        .next()
        .flatten()
        .filter(|first| first.is_unilateral() && sides.all(|s| s == Some(*first)));
    info.resolved_view = crate::extraction::view_position::structured_projection(dcm);
    info.exclusion = crate::extraction::acquisition::exclusion(dcm);
    info.excluded_acquisition = match info.exclusion {
        Some("failed_exposure") => {
            crate::extraction::acquisition::acquisition_exclusion(dcm).is_some()
        }
        Some(_) => true,
        None => false,
    };
}

fn read_dicom_info(
    input: &Path,
    path: &Path,
    planning: bool,
) -> std::result::Result<DicomFileInfo, String> {
    let dcm = open_dicom_metadata(path)?;
    let mut info = dicom_info_from_file(input, path, &dcm);
    if planning {
        // Nonstandard extensions still contribute projection evidence.
        // Their records are never candidates for preferred 2D views.
        let _ = planning_metadata(&mut info, &dcm);
    }
    Ok(info)
}

fn read_dicom_info_with_record(
    input: &Path,
    path: &Path,
    record_errors_as_warnings: bool,
) -> std::result::Result<(DicomFileInfo, Option<Result<MammogramRecord>>), String> {
    let dcm = open_dicom_metadata(path)?;
    let mut info = dicom_info_from_file(input, path, &dcm);
    let metadata = planning_metadata(&mut info, &dcm);
    let record = if let Some(modality) = non_mg_modality(&info) {
        record_errors_as_warnings.then(|| {
            Err(MammocatError::ExtractionError(format!(
                "Expected modality=MG, found {modality}"
            )))
        })
    } else {
        Some(metadata.and_then(|m| {
            MammogramRecord::from_dicom_with_metadata(path.to_path_buf(), &dcm, m, info.exclusion)
        }))
    };
    Ok((info, record))
}

fn non_mg_modality(info: &DicomFileInfo) -> Option<&str> {
    info.modality
        .as_deref()
        .filter(|modality| !modality.eq_ignore_ascii_case("MG"))
}

fn open_dicom_metadata(
    path: &Path,
) -> std::result::Result<FileDicomObject<InMemDicomObject>, String> {
    OpenFileOptions::new()
        .read_until(PIXEL_DATA_TAG)
        .open_file(path)
        .map_err(|e| format!("not a readable DICOM file: {}", e))
}

fn dicom_info_from_file(
    input: &Path,
    path: &Path,
    dcm: &FileDicomObject<InMemDicomObject>,
) -> DicomFileInfo {
    let relative_path = path.strip_prefix(input).unwrap_or(path).to_path_buf();

    let concatenation = [
        get_string(dcm, tags::CONCATENATION_UID),
        get_string(dcm, tags::SOP_INSTANCE_UID_OF_CONCATENATION_SOURCE),
    ];
    DicomFileInfo {
        // The first fragment has offset zero. The total count is optional.
        split_part: get_u16(dcm, tags::IN_CONCATENATION_NUMBER).is_some_and(|v| v >= 1)
            || (concatenation.iter().any(Option::is_some)
                && get_i32(dcm, tags::CONCATENATION_FRAME_OFFSET_NUMBER) == Some(0))
            || get_u16(dcm, tags::IN_CONCATENATION_TOTAL_NUMBER).is_some_and(|v| v > 1)
            || get_i32(dcm, tags::CONCATENATION_FRAME_OFFSET_NUMBER).is_some_and(|v| v > 0),
        volumetric: get_string(dcm, tags::VOLUMETRIC_PROPERTIES)
            .is_some_and(|v| v.eq_ignore_ascii_case("VOLUME"))
            || concatenation.iter().any(Option::is_some),
        concatenation,
        excluded_acquisition: false,
        exclusion: None,
        resolved_view: None,
        resolved_side: None,
        structured_2d: false,
        inferred_2d: false,
        dbt_slice: false,
        relative_path,
        study_instance_uid: get_string(dcm, tags::STUDY_INSTANCE_UID),
        series_instance_uid: get_string(dcm, tags::SERIES_INSTANCE_UID),
        sop_class_uid: get_string(dcm, tags::SOP_CLASS_UID),
        transfer_syntax_uid: Some(
            dcm.meta()
                .transfer_syntax()
                .trim_end_matches('\0')
                .to_string(),
        ),
        modality: get_string(dcm, tags::MODALITY),
        number_of_frames: get_i32(dcm, tags::NUMBER_OF_FRAMES),
        instance_number: get_i32(dcm, tags::INSTANCE_NUMBER),
        slice_location: get_string(dcm, tags::SLICE_LOCATION)
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite()),
        image_position_z: get_image_position_z(dcm),
        rows: get_u16(dcm, tags::ROWS),
        columns: get_u16(dcm, tags::COLUMNS),
        samples_per_pixel: get_u16(dcm, tags::SAMPLES_PER_PIXEL),
        photometric_interpretation: get_string(dcm, tags::PHOTOMETRIC_INTERPRETATION),
        bits_allocated: get_u16(dcm, tags::BITS_ALLOCATED),
        bits_stored: get_u16(dcm, tags::BITS_STORED),
        high_bit: get_u16(dcm, tags::HIGH_BIT),
        pixel_representation: get_u16(dcm, tags::PIXEL_REPRESENTATION),
        image_laterality: get_string(dcm, tags::IMAGE_LATERALITY),
        laterality: get_string(dcm, tags::LATERALITY),
        view_position: get_string(dcm, tags::VIEW_POSITION),
        series_description: get_string(dcm, tags::SERIES_DESCRIPTION),
        image_type: get_multi_string(dcm, tags::IMAGE_TYPE),
        frame_type: Vec::new(),
        contrast_addition: false,
        plane_positions: [None; 3],
        orientation: None,
        reference_uid: get_string(dcm, tags::FRAME_OF_REFERENCE_UID),
        meta_class: Some(dcm.meta().media_storage_sop_class_uid().trim().to_owned()),
        frame_stacks: Vec::new(),
        stack_position: None,
        sop_uid: get_string(dcm, tags::SOP_INSTANCE_UID).or_else(|| {
            let uid = dcm.meta().media_storage_sop_instance_uid().trim();
            (!uid.is_empty()).then(|| uid.to_owned())
        }),
    }
}

fn is_multiframe_dbt(info: &DicomFileInfo) -> bool {
    info.number_of_frames.unwrap_or(1) > 1
        && string_eq(&info.modality, "MG")
        && (string_eq(&info.sop_class_uid, BREAST_TOMOSYNTHESIS_SOP_CLASS_UID)
            || has_dbt_text_evidence(info))
}

fn has_dbt_evidence(items: &[DicomFileInfo]) -> bool {
    items.iter().any(has_dbt_text_evidence)
}

fn selection_exclusions(
    infos: &[DicomFileInfo],
) -> (BTreeMap<PathBuf, &'static str>, BTreeSet<PathBuf>) {
    // Concatenation and source UIDs identify split objects even without a series.
    // Keep the UID namespaces separate and never join distinct known studies.
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Link<'a> {
        Series(&'a str),
        Instance(&'a str),
        Stack(&'a str, &'a str),
        Concatenation(&'a str),
    }

    // A missing ordinal on one fragment does not invalidate split evidence
    // from another fragment. Ignore copied identifiers on standalone 2D views.
    let mut fragments = BTreeMap::new();
    for info in infos
        .iter()
        .filter(|i| i.split_part || i.stack_position.is_some_and(|n| n > 1))
    {
        for (index, uid) in info.concatenation.iter().enumerate() {
            if let Some(uid) = uid {
                fragments
                    .entry((index, uid))
                    .or_insert_with(Vec::new)
                    .push(info);
            }
        }
    }
    fn keys<'a>(
        info: &'a DicomFileInfo,
        fragments: &BTreeMap<(usize, &String), Vec<&DicomFileInfo>>,
    ) -> impl Iterator<Item = Link<'a>> + use<'a> {
        let independent = info.number_of_frames.unwrap_or(1) == 1 && has_explicit_2d_evidence(info);
        let fragment = |index: usize| {
            info.concatenation[index]
                .as_ref()
                .filter(|uid| {
                    !independent
                        || fragments.get(&(index, *uid)).is_some_and(|parts| {
                            parts.iter().any(|part| {
                                info.study_instance_uid
                                    .as_ref()
                                    .zip(part.study_instance_uid.as_ref())
                                    .is_none_or(|(a, b)| a == b)
                                    && info
                                        .series_instance_uid
                                        .as_ref()
                                        .zip(part.series_instance_uid.as_ref())
                                        .is_none_or(|(a, b)| a == b)
                                    && info
                                        .resolved_side
                                        .zip(part.resolved_side)
                                        .is_none_or(|(a, b)| a == b)
                                    && info
                                        .resolved_view
                                        .zip(part.resolved_view)
                                        .is_none_or(|(a, b)| a == b)
                            })
                        })
                })
                .map(String::as_str)
        };
        [
            info.series_instance_uid.as_deref().map(Link::Series),
            info.sop_uid.as_deref().map(Link::Instance),
            fragment(0).map(Link::Concatenation),
            fragment(1).map(Link::Instance),
        ]
        .into_iter()
        .flatten()
        .chain(
            info.frame_stacks
                .iter()
                .map(|(org, id)| Link::Stack(org, id)),
        )
    }

    let mut members = BTreeMap::new();
    let mut pending = Vec::new();
    let mut blocked = BTreeMap::new();
    let mut paths = BTreeSet::new();
    for info in infos {
        for key in keys(info, &fragments) {
            members.entry(key).or_insert_with(Vec::new).push(info);
            if let Some(reason) = info.exclusion {
                pending.push((key, info.study_instance_uid.as_ref(), reason));
            }
        }
        if let Some(reason) = info.exclusion {
            blocked.insert(info.relative_path.clone(), reason);
            paths.insert(info.relative_path.clone());
        }
    }

    // Follow partial headers through a member carrying both identifiers.
    // A missing study can inherit context but cannot connect two known studies.
    let mut visited = BTreeSet::new();
    // Keep a linked component together for ordering, including endpoints
    // that carry a concatenation identifier but no series identifier.
    // Visit study-less rejection seeds first so that input order cannot
    // narrow the set of reachable study contexts.
    pending.sort_unstable_by_key(|&(key, study, reason)| (study, key, reason));
    for seed in pending {
        if visited.contains(&(seed.0, seed.1)) {
            continue;
        }
        // A new seed can overlap a completed traversal. Include that overlap
        // in its ordering evidence rather than truncating the component.
        let mut reached = BTreeSet::from([(seed.0, seed.1)]);
        let mut expanded = BTreeSet::new();
        let mut queue = vec![seed];
        let mut component = BTreeMap::new();
        let mut linked = BTreeSet::new();
        while let Some((key, study, reason)) = queue.pop() {
            let compatible = |info: &DicomFileInfo| {
                study
                    .zip(info.study_instance_uid.as_ref())
                    .is_none_or(|(a, b)| a == b)
            };
            let group = &members[&key];
            // Repeated copies of one eligible instance cannot confirm a link.
            let check_links = !matches!(key, Link::Series(_))
                && group.iter().any(|i| {
                    i.exclusion.is_some() || i.sop_uid.is_none() || i.sop_uid != group[0].sop_uid
                });
            for &info in group.iter().filter(|i| compatible(i)) {
                let own = info.study_instance_uid.as_ref();
                blocked.entry(info.relative_path.clone()).or_insert(reason);
                let context = study.or(own);
                // Reuse the same borrowed header across compatible contexts.
                // An unscoped match already applies to every study in this component.
                if context.is_none() || !component.contains_key(&(None, &info.relative_path)) {
                    component.insert((context, &info.relative_path), info);
                }
                if check_links {
                    for other in group.iter().filter(|other| {
                        other.relative_path != info.relative_path
                            && (other.exclusion.is_some()
                                || other.sop_uid.is_none()
                                || other.sop_uid != info.sop_uid)
                            && compatible(other)
                            && own
                                .zip(other.study_instance_uid.as_ref())
                                .is_none_or(|(a, b)| a == b)
                    }) {
                        let peer = other.study_instance_uid.as_ref();
                        linked.insert((context.or(peer), &info.relative_path));
                        if context.is_some() || peer.is_none() {
                            break;
                        }
                    }
                }
                if expanded.insert((&info.relative_path, context)) {
                    for other in keys(info, &fragments).filter(|other| *other != key) {
                        if reached.insert((other, context)) {
                            queue.push((other, context, reason));
                        }
                    }
                }
            }
        }
        visited.extend(reached);
        let mut studies = BTreeMap::new();
        for ((study, _), info) in component {
            studies.entry(study).or_insert_with(Vec::new).push(info);
        }
        let unscoped = studies.remove(&None).unwrap_or_default();
        if studies.is_empty() {
            studies.insert(None, Vec::new());
        }
        for (study, mut group) in studies {
            group.extend_from_slice(&unscoped);
            let mut stacks = BTreeSet::new();
            mark_stack_members(
                group
                    .iter()
                    .copied()
                    .filter(|i| stack_candidate(i))
                    .collect(),
                &mut stacks,
            );
            // Propagate membership only inside this study context. A copy
            // without a study UID cannot pass an inherited exclusion onward.
            let mut excluded_instances = BTreeSet::new();
            for info in &group {
                let path = &info.relative_path;
                if info.exclusion.is_some()
                    || linked.contains(&(study, path))
                    || linked.contains(&(None, path))
                    || !has_independent_2d_evidence(info, stacks.contains(path))
                {
                    paths.insert(path.clone());
                    if let Some(uid) = &info.sop_uid {
                        excluded_instances.insert(uid);
                    }
                }
            }
            for info in group {
                if info
                    .sop_uid
                    .as_ref()
                    .is_some_and(|uid| excluded_instances.contains(uid))
                {
                    paths.insert(info.relative_path.clone());
                }
            }
        }
    }
    (blocked, paths)
}

// Aggregate ordering evidence once per compatible projection. A series
// description is weaker than distinct spatial positions, but instance
// numbers alone cannot disprove an explicit synthetic view name.
#[derive(Clone, Default)]
struct StackEvidence {
    planes: Vec<(Option<String>, [Option<PlanePosition>; 3])>,

    first_location: Option<f64>,
    first_instance: Option<i32>,
    distinct_positions: bool,
    distinct_instances: bool,
    first_derived: Option<i32>,
    distinct_derived: bool,
    missing_position: bool,
    tomo: bool,
    slice: bool,
}

fn reconstruction_type(info: &DicomFileInfo) -> bool {
    info.image_type.iter().chain(&info.frame_type).any(|v| {
        matches!(
            v.to_ascii_uppercase().as_str(),
            "TOMOSYNTHESIS" | "MAXIMUM" | "MEAN"
        )
    })
}

fn scout_only(info: &DicomFileInfo) -> bool {
    !has_slice_marker(info)
        && !reconstruction_type(info)
        && info.image_type.iter().chain(&info.frame_type).any(|s| {
            matches!(
                crate::extraction::acquisition::acquisition_mode(&s.to_ascii_uppercase()),
                "TOMO_SCOUT" | "STEREO_SCOUT" | "STEREO"
            )
        })
}

fn supplies_geometry(info: &DicomFileInfo) -> bool {
    info.number_of_frames.unwrap_or(1) == 1
        && !has_explicit_2d_evidence(info)
        && !scout_only(info)
        && (!info.excluded_acquisition || strong_slice_evidence(info) || reconstruction_type(info))
        && (has_stack_evidence(info)
            || !info
                .image_type
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("ORIGINAL")))
}

impl StackEvidence {
    fn observe(&mut self, info: &DicomFileInfo, direction: Option<[f64; 3]>) {
        if info.number_of_frames.unwrap_or(1) == 1 && has_explicit_2d_evidence(info) {
            return;
        }
        if scout_only(info) {
            return;
        }
        self.tomo |= has_stack_evidence(info);
        self.distinct_positions |= info.stack_position.is_some_and(|position| position > 1);
        if !supplies_geometry(info) {
            return;
        }
        if let Some(location) = info.slice_location {
            self.distinct_positions |= *self.first_location.get_or_insert(location) != location;
        }
        let marked = has_slice_marker(info) || info.dbt_slice;
        let ordered = marked || (info.volumetric && stack_description(info)) || !named_2d(info);
        self.slice |= ordered && strong_slice_evidence(info);
        // Compare independent files only. A missing functional-group position
        // may be supplied by another source, but two known coordinate systems
        // cannot establish a distance across frames of reference.
        let positions = info.plane_positions.map(|plane| {
            plane.map(|mut p| {
                p.normal = p.normal.or(direction);
                p
            })
        });
        if !self.is_stack() && positions.iter().any(Option::is_some) {
            let mut duplicate = false;
            for (reference, previous) in &self.planes {
                if reference
                    .as_ref()
                    .zip(info.reference_uid.as_ref())
                    .is_some_and(|(a, b)| a != b)
                {
                    continue;
                }
                if reference == &info.reference_uid && previous == &positions {
                    duplicate = true;
                }
                for (index, plane) in positions.iter().enumerate() {
                    let Some(position) = plane else {
                        continue;
                    };
                    if previous.iter().enumerate().any(|(j, other)| {
                        // A shared vs per-frame comparison is necessary when
                        // the two files store their positions in different groups.
                        (index == j || (previous[index].is_none() || positions[j].is_none()))
                            && other.is_some_and(|other| other.separated(*position))
                    }) {
                        self.distinct_positions = true;
                        break;
                    }
                }
                if self.distinct_positions {
                    break;
                }
            }
            if !duplicate && !self.distinct_positions {
                self.planes.push((info.reference_uid.clone(), positions));
            }
        }
        let ordinary_repeat = info
            .image_type
            .first()
            .is_some_and(|s| s.eq_ignore_ascii_case("ORIGINAL"));
        if ordered && (!info.excluded_acquisition || strong_slice_evidence(info)) {
            if let Some(n) = info.instance_number {
                if !ordinary_repeat && !contrast_exposure(info) {
                    self.missing_position |= info.plane_positions.iter().all(Option::is_none);
                    self.distinct_derived |= *self.first_derived.get_or_insert(n) != n;
                }
                self.distinct_instances |= *self.first_instance.get_or_insert(n) != n;
            }
        }
    }

    fn is_stack(&self) -> bool {
        self.tomo
            && (self.distinct_positions
                || (self.missing_position && self.distinct_derived)
                || (self.slice && self.distinct_instances))
    }
}

fn selection_class(info: &DicomFileInfo) -> &Option<String> {
    if info.sop_class_uid.is_some() {
        &info.sop_class_uid
    } else {
        &info.meta_class
    }
}

fn ct_slice_storage(info: &DicomFileInfo) -> bool {
    [uids::CT_IMAGE_STORAGE, uids::ENHANCED_CT_IMAGE_STORAGE]
        .iter()
        .any(|uid| string_eq(selection_class(info), uid))
}

fn legacy_slice_storage(info: &DicomFileInfo) -> bool {
    ct_slice_storage(info) || string_eq(selection_class(info), BREAST_TOMOSYNTHESIS_SOP_CLASS_UID)
}

// Keep selection evidence separate from standalone conversion eligibility.
fn strong_slice_evidence(info: &DicomFileInfo) -> bool {
    info.split_part
        || info.stack_position.is_some()
        || !info.frame_stacks.is_empty()
        || info.volumetric
        || has_slice_marker(info)
        || info.dbt_slice
        || legacy_slice_storage(info)
}

fn has_stack_evidence(info: &DicomFileInfo) -> bool {
    strong_slice_evidence(info)
        || (info.number_of_frames.unwrap_or(1) > 1 && reconstruction_type(info))
        || stack_description(info)
        || info.image_type.iter().chain(&info.frame_type).any(|s| {
            let token = s.to_ascii_uppercase();
            token == "DBT" || (token.contains("TOMO") && !token.contains("PROJ"))
        })
}

fn stack_description(info: &DicomFileInfo) -> bool {
    info.series_description.as_deref().is_some_and(|s| {
        s.to_ascii_lowercase().contains("tomo")
            || s.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word.eq_ignore_ascii_case("DBT"))
    })
}

fn contrast_exposure(info: &DicomFileInfo) -> bool {
    info.contrast_addition
        || info.image_type.iter().chain(&info.frame_type).any(|part| {
            matches!(
                part.to_ascii_uppercase().as_str(),
                "POST_CONTRAST" | "PRE_CONTRAST" | "LOW_ENERGY" | "HIGH_ENERGY"
            )
        })
}

fn stack_candidate(info: &DicomFileInfo) -> bool {
    if info.number_of_frames.unwrap_or(1) > 1 {
        return info.exclusion.is_some() || has_stack_evidence(info);
    }
    if info.exclusion.is_none()
        && named_2d(info)
        && !stack_description(info)
        && !has_slice_marker(info)
        && !info.dbt_slice
        && !info.split_part
        && !info.volumetric
        && info.plane_positions.iter().all(Option::is_none)
        && info.slice_location.is_none()
        && info.stack_position.is_none()
        && info.frame_stacks.is_empty()
    {
        return false;
    }
    if !strong_slice_evidence(info)
        && contrast_exposure(info)
        && info
            .image_type
            .first()
            .is_some_and(|s| s.eq_ignore_ascii_case("ORIGINAL"))
    {
        return false;
    }
    if info.exclusion.is_some() {
        return true;
    }
    info.stack_position.is_some() || !has_explicit_2d_evidence(info)
}

// Partition on each known field before collecting ordering evidence. A missing
// value participates in each compatible group without joining conflicting ones.
fn partition_projection<'a, K: Eq + std::hash::Hash>(
    infos: Vec<&'a DicomFileInfo>,
    key: impl Fn(&DicomFileInfo) -> Option<K>,
    mut visit: impl FnMut(Vec<&'a DicomFileInfo>),
) {
    let mut groups = std::collections::HashMap::new();
    let mut unknown = Vec::new();
    for info in infos {
        if let Some(value) = key(info) {
            groups.entry(value).or_insert_with(Vec::new).push(info);
        } else {
            unknown.push(info);
        }
    }
    if groups.is_empty() {
        visit(unknown);
    } else {
        for mut group in groups.into_values() {
            group.extend_from_slice(&unknown);
            visit(group);
        }
    }
}

fn mark_stack_members(infos: Vec<&DicomFileInfo>, paths: &mut BTreeSet<PathBuf>) {
    partition_projection(
        infos,
        |i| i.resolved_side,
        |side| {
            partition_projection(
                side,
                |i| i.resolved_view,
                |view| {
                    if !mark_geometry(&view, paths) {
                        // Ambiguous, excessively fragmented geometry in a rejected
                        // component cannot safely establish independent views.
                        if view.iter().any(|info| has_stack_evidence(info)) {
                            paths.extend(
                                view.iter()
                                    .filter(|info| {
                                        info.number_of_frames.unwrap_or(1) == 1
                                            && (info.stack_position.is_some()
                                                || !has_explicit_2d_evidence(info))
                                    })
                                    .map(|info| info.relative_path.clone()),
                            );
                        }
                    }
                },
            );
        },
    );
}

// Bound the total work across all wildcard dimensions. A complete header
// visits five partitions. Allow extra work for partial headers,
// with a small fixed allowance for short series.
fn mark_geometry(infos: &[&DicomFileInfo], paths: &mut BTreeSet<PathBuf>) -> bool {
    #[derive(Hash, Eq, PartialEq)]
    enum Key<'a> {
        Reference(&'a str),
        Stack(&'a str, &'a str),
        Size(u16),
    }
    let mut remaining = infos.len().saturating_mul(64).max(4096);
    let mut pending = vec![(0, infos.to_vec())];
    while let Some((axis, group)) = pending.pop() {
        if axis == 4 {
            // Parallelism within tolerance is not transitive. Evaluate each
            // observed direction against all compatible planes, including
            // overlapping neighborhoods, independently of discovery order.
            let mut directions: BTreeSet<_> = group
                .iter()
                .filter(|info| supplies_geometry(info))
                .filter_map(|info| info.orientation.map(|n| Some(n.map(f64::to_bits))))
                .collect();
            if directions.is_empty() {
                directions.insert(None);
            }
            for direction in directions {
                let Some(left) = remaining.checked_sub(group.len()) else {
                    return false;
                };
                remaining = left;
                let normal = direction.map(|n| n.map(f64::from_bits));
                let compatible = || {
                    group.iter().copied().filter(|i| {
                        normal
                            .zip(i.orientation)
                            .is_none_or(|(a, b)| parallel(a, b))
                    })
                };
                let mut evidence = StackEvidence::default();
                for info in compatible() {
                    let Some(left) = remaining.checked_sub(evidence.planes.len()) else {
                        return false;
                    };
                    remaining = left;
                    evidence.observe(info, normal);
                    if evidence.is_stack() {
                        // An unmarked original can lie between confirmed slices.
                        // Do not let it establish a stack or extend its spatial bounds.
                        let depth = |plane: &PlanePosition| {
                            let n = normal.unwrap_or([0., 0., 1.]);
                            (0..3).map(|i| plane.point[i] * n[i]).sum::<f64>()
                        };
                        let bounds = |field: fn(&DicomFileInfo) -> Option<f64>| {
                            compatible()
                                .filter(|i| supplies_geometry(i))
                                .filter_map(field)
                                .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                                    (lo.min(v), hi.max(v))
                                })
                        };
                        let location = bounds(|i| i.slice_location);
                        let ordinal = bounds(|i| i.instance_number.map(f64::from));
                        let between = |v: f64, (lo, hi): (f64, f64)| lo < v && v < hi;
                        let (low, high) = compatible()
                            .filter(|i| supplies_geometry(i))
                            .flat_map(|i| i.plane_positions.iter().flatten().map(depth))
                            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                                (lo.min(v), hi.max(v))
                            });
                        let interior = |i: &DicomFileInfo| {
                            // Copied plane coordinates may contradict both other
                            // ordering fields. Check each within the confirmed stack.
                            i.plane_positions
                                .iter()
                                .flatten()
                                .map(depth)
                                .any(|v| between(v, (low, high)))
                                || i.slice_location.is_some_and(|v| between(v, location))
                                || i.instance_number
                                    .is_some_and(|n| between(f64::from(n), ordinal))
                        };
                        // A first position alone is also common on generated views.
                        // Require a later position in the same geometry group.
                        let numbered =
                            compatible().any(|i| i.stack_position.is_some_and(|n| n > 1));
                        paths.extend(
                            compatible()
                                .filter(|i| numbered || !has_explicit_2d_evidence(i))
                                .filter(|i| {
                                    has_stack_evidence(i)
                                        || !i
                                            .image_type
                                            .first()
                                            .is_some_and(|s| s.eq_ignore_ascii_case("ORIGINAL"))
                                        || interior(i)
                                })
                                .map(|member| member.relative_path.clone()),
                        );
                        break;
                    }
                }
            }
            continue;
        }
        // Stack IDs distinguish siblings only within one organization.
        // Separate organizations can still describe the same spatial stack.
        let shared_org = axis == 1 && {
            let mut orgs = group
                .iter()
                .filter_map(|i| match i.frame_stacks.as_slice() {
                    [(org, _)] => Some(org),
                    _ => None,
                });
            orgs.next()
                .is_some_and(|first| orgs.all(|org| org == first))
        };
        let mut known = std::collections::HashMap::new();
        let mut unknown = Vec::new();
        for info in group {
            let key = match axis {
                0 => info.reference_uid.as_deref().map(Key::Reference),
                1 => match info.frame_stacks.as_slice() {
                    [(org, id)] if shared_org => Some(Key::Stack(org, id)),
                    _ => None,
                },
                2 => info.rows.filter(|v| *v > 0).map(Key::Size),
                _ => info.columns.filter(|v| *v > 0).map(Key::Size),
            };
            if let Some(key) = key {
                known.entry(key).or_insert_with(Vec::new).push(info);
            } else {
                unknown.push(info);
            }
        }
        if known.is_empty() {
            pending.push((axis + 1, unknown));
        } else {
            let cost = known.len().saturating_mul(unknown.len());
            let Some(left) = remaining.checked_sub(cost) else {
                return false;
            };
            remaining = left;
            for mut group in known.into_values() {
                group.extend_from_slice(&unknown);
                pending.push((axis + 1, group));
            }
        }
    }
    true
}

fn has_slice_marker(info: &DicomFileInfo) -> bool {
    // DICOM PS3.3 C.8.21.6.1.1 distinguishes reconstructed slices
    // from generated 2D views in both Image Type and Frame Type.
    [&info.image_type, &info.frame_type].iter().any(|fields| {
        fields.iter().any(|s| {
            matches!(
                s.to_ascii_uppercase().as_str(),
                "TOMO"
                    | "VOLUME"
                    | "TOMO_VOLUME"
                    | "DBT_VOLUME"
                    | "TOMO_SLICE"
                    | "TOMO_RECON"
                    | "TOMO_RECONSTRUCTION"
                    | "DBT_SLICE"
                    | "DBT_RECON"
                    | "DBT_RECONSTRUCTION"
            )
        }) || fields.windows(2).any(|pair| {
            pair[0].eq_ignore_ascii_case("TOMOSYNTHESIS")
                && !(info.structured_2d && pair[1].eq_ignore_ascii_case("MAXIMUM"))
                && matches!(
                    pair[1].to_ascii_uppercase().as_str(),
                    "NONE" | "MAXIMUM" | "MEAN"
                )
        })
    })
}

fn has_explicit_2d_evidence(info: &DicomFileInfo) -> bool {
    info.stack_position.is_none_or(|n| n <= 1)
        && !info.split_part
        && !info.dbt_slice
        && !has_slice_marker(info)
        && (info.structured_2d
            || (info.contrast_addition
                && selection_class(info).as_deref().is_some_and(|uid| {
                    CONVENTIONAL_MAMMOGRAPHY_SOP_CLASS_UIDS.contains(&uid)
                        || uid == BREAST_TOMOSYNTHESIS_SOP_CLASS_UID
                }))
            || info.image_type.iter().chain(&info.frame_type).any(|part| {
                matches!(
                    part.trim().to_ascii_uppercase().as_str(),
                    "TOMO_2D" | "GENERATED_2D" | "LAPLACIAN_MIP"
                )
            }))
}

fn named_2d(info: &DicomFileInfo) -> bool {
    info.inferred_2d
        || info.series_description.as_ref().is_some_and(|s| {
            crate::extraction::mammo_type::named_synthetic_view(&s.to_ascii_lowercase())
        })
}

fn has_independent_2d_evidence(info: &DicomFileInfo, stack: bool) -> bool {
    !info.split_part
        && !info.dbt_slice
        && info.number_of_frames.unwrap_or(1) == 1
        && !stack
        && !has_slice_marker(info)
        && (has_explicit_2d_evidence(info)
            || named_2d(info)
            || (!info.volumetric && !legacy_slice_storage(info)))
}

fn is_clearly_conventional_mammography(info: &DicomFileInfo) -> bool {
    string_eq(&info.modality, "MG")
        && info
            .sop_class_uid
            .as_deref()
            .map(|uid| CONVENTIONAL_MAMMOGRAPHY_SOP_CLASS_UIDS.contains(&uid))
            .unwrap_or(false)
        && !has_dbt_text_evidence(info)
}

fn has_dbt_text_evidence(info: &DicomFileInfo) -> bool {
    string_eq(&info.sop_class_uid, BREAST_TOMOSYNTHESIS_SOP_CLASS_UID)
        || info
            .series_description
            .as_deref()
            .map(|s| s.to_ascii_lowercase().contains("tomo"))
            .unwrap_or(false)
        || info
            .image_type
            .iter()
            .any(|s| s.to_ascii_lowercase().contains("tomo"))
}

fn validate_old_format_dbt_series(
    key: &SeriesKey,
    mut items: Vec<DicomFileInfo>,
) -> std::result::Result<DbtSeriesFinding, DbtUnsupportedSeries> {
    let source_paths = |items: &[DicomFileInfo]| {
        items
            .iter()
            .map(|i| relative_string(&i.relative_path))
            .collect::<Vec<_>>()
    };
    let unsupported = |reason: String, paths: Vec<String>| DbtUnsupportedSeries {
        study_instance_uid: Some(key.study_instance_uid.clone()),
        series_instance_uid: Some(key.series_instance_uid.clone()),
        source_paths: paths,
        reason,
    };

    for item in &items {
        let modality = item.modality.as_deref().unwrap_or("");
        if !modality.eq_ignore_ascii_case("CT") && !modality.eq_ignore_ascii_case("MG") {
            return Err(unsupported(
                format!(
                    "unsupported source modality {}; expected CT or MG",
                    modality
                ),
                source_paths(&items),
            ));
        }

        let frames = item.number_of_frames.unwrap_or(1);
        if frames != 1 {
            return Err(unsupported(
                "old-format DBT slices must be single-frame files".to_string(),
                source_paths(&items),
            ));
        }

        let transfer_syntax = item.transfer_syntax_uid.as_deref().unwrap_or("");
        if !SUPPORTED_TRANSFER_SYNTAXES.contains(&transfer_syntax) {
            return Err(unsupported(
                format!("unsupported transfer syntax {}", transfer_syntax),
                source_paths(&items),
            ));
        }
    }

    let expected_geometry = match geometry(&items[0]) {
        Some(expected_geometry) => expected_geometry,
        None => {
            return Err(unsupported(
                "missing required pixel geometry tags".to_string(),
                source_paths(&items),
            ));
        }
    };
    if items
        .iter()
        .skip(1)
        .any(|item| geometry(item) != Some(expected_geometry.clone()))
    {
        return Err(unsupported(
            "mixed image dimensions or pixel attributes in DBT series".to_string(),
            source_paths(&items),
        ));
    }

    let laterality = consistent_code(items.iter().filter_map(effective_laterality), "laterality")
        .map_err(|reason| unsupported(reason, source_paths(&items)))?;
    let view_position = consistent_view_position(&items)
        .map_err(|reason| unsupported(reason, source_paths(&items)))?;

    sort_frames(&mut items).map_err(|reason| unsupported(reason, source_paths(&items)))?;

    let source_modality = consistent_code(
        items.iter().filter_map(|item| item.modality.as_deref()),
        "modality",
    )
    .map_err(|reason| unsupported(reason, source_paths(&items)))?;
    let relative_parent = common_relative_parent(&items);
    let series_description = items[0].series_description.clone();

    Ok(DbtSeriesFinding {
        study_instance_uid: key.study_instance_uid.clone(),
        series_instance_uid: key.series_instance_uid.clone(),
        source_paths: items
            .iter()
            .map(|i| relative_string(&i.relative_path))
            .collect(),
        relative_parent,
        frame_count: items.len(),
        laterality,
        view_position: view_position.to_string(),
        source_modality,
        series_description,
    })
}

fn validate_contiguous_instance_numbers(
    instance_numbers: &[i32],
) -> std::result::Result<(), String> {
    let unique: BTreeSet<i32> = instance_numbers.iter().copied().collect();
    if unique.len() != instance_numbers.len() {
        return Err("duplicate InstanceNumber values in DBT series".to_string());
    }
    if instance_numbers
        .windows(2)
        .any(|window| window[1] != window[0] + 1)
    {
        return Err("non-contiguous InstanceNumber values in DBT series".to_string());
    }
    Ok(())
}

fn series_finding_from_single(key: &SeriesKey, info: &DicomFileInfo) -> DbtSeriesFinding {
    let relative_parent = info
        .relative_path
        .parent()
        .map(relative_string)
        .unwrap_or_default();
    let view_position = derive_view_position(std::slice::from_ref(info))
        .map(|view| view.to_string())
        .unwrap_or_else(|| "UNKNOWN".to_string());
    let laterality = effective_laterality(info).unwrap_or("").to_string();

    DbtSeriesFinding {
        study_instance_uid: key.study_instance_uid.clone(),
        series_instance_uid: key.series_instance_uid.clone(),
        source_paths: vec![relative_string(&info.relative_path)],
        relative_parent,
        frame_count: info.number_of_frames.unwrap_or(1).max(1) as usize,
        laterality,
        view_position,
        source_modality: info.modality.clone().unwrap_or_default(),
        series_description: info.series_description.clone(),
    }
}

fn series_finding_from_multiframe_group(
    key: &SeriesKey,
    items: &[DicomFileInfo],
) -> DbtSeriesFinding {
    let laterality = consistent_code(items.iter().filter_map(effective_laterality), "laterality")
        .unwrap_or_default();
    let view_position = consistent_view_position(items)
        .map(str::to_string)
        .unwrap_or_else(|_| "UNKNOWN".to_string());
    let source_modality = consistent_code(
        items.iter().filter_map(|item| item.modality.as_deref()),
        "modality",
    )
    .unwrap_or_default();

    DbtSeriesFinding {
        study_instance_uid: key.study_instance_uid.clone(),
        series_instance_uid: key.series_instance_uid.clone(),
        source_paths: items
            .iter()
            .map(|i| relative_string(&i.relative_path))
            .collect(),
        relative_parent: common_relative_parent(items),
        frame_count: items
            .iter()
            .map(|item| item.number_of_frames.unwrap_or(1).max(1) as usize)
            .sum(),
        laterality,
        view_position,
        source_modality,
        series_description: items[0].series_description.clone(),
    }
}

fn file_finding(info: &DicomFileInfo) -> DbtFileFinding {
    DbtFileFinding {
        source_path: relative_string(&info.relative_path),
        relative_path: relative_string(&info.relative_path),
        modality: info.modality.clone(),
        sop_class_uid: info.sop_class_uid.clone(),
        series_instance_uid: info.series_instance_uid.clone(),
    }
}

fn geometry(info: &DicomFileInfo) -> Option<Geometry> {
    Some(Geometry {
        rows: info.rows?,
        columns: info.columns?,
        samples_per_pixel: info.samples_per_pixel?,
        photometric_interpretation: info.photometric_interpretation.clone()?,
        bits_allocated: info.bits_allocated?,
        bits_stored: info.bits_stored?,
        high_bit: info.high_bit?,
        pixel_representation: info.pixel_representation?,
    })
}

fn effective_laterality(info: &DicomFileInfo) -> Option<&str> {
    info.image_laterality
        .as_deref()
        .or(info.laterality.as_deref())
        .filter(|s| !s.trim().is_empty())
}

fn derive_view_position(items: &[DicomFileInfo]) -> Option<&'static str> {
    for info in items {
        if let Some(view_position) = first_view_position_candidate(info) {
            return Some(view_position);
        }
    }
    None
}

fn consistent_view_position(items: &[DicomFileInfo]) -> std::result::Result<&'static str, String> {
    let candidates = items
        .iter()
        .flat_map(view_position_candidates)
        .collect::<BTreeSet<_>>();
    match candidates.len() {
        0 => Err("missing or unknown view position".to_string()),
        1 => Ok(candidates.into_iter().next().unwrap()),
        _ => Err("mixed view position values".to_string()),
    }
}

fn first_view_position_candidate(info: &DicomFileInfo) -> Option<&'static str> {
    view_position_candidates(info).into_iter().next()
}

fn view_position_candidates(info: &DicomFileInfo) -> Vec<&'static str> {
    [&info.view_position, &info.series_description]
        .into_iter()
        .filter_map(|value| value.as_deref())
        .filter_map(recognized_view_position)
        .collect()
}

fn recognized_view_position(value: &str) -> Option<&'static str> {
    let parsed = parse_view_position(value, false);
    (!parsed.is_unknown()).then(|| view_position_code(parsed))
}

fn view_position_code(view: ViewPosition) -> &'static str {
    match view {
        ViewPosition::Ml => "ML",
        ViewPosition::Mlo => "MLO",
        ViewPosition::Lm => "LM",
        ViewPosition::Lmo => "LMO",
        ViewPosition::Cc => "CC",
        ViewPosition::Fb => "FB",
        ViewPosition::Sio => "SIO",
        ViewPosition::Iso => "ISO",
        ViewPosition::Xccl => "XCCL",
        ViewPosition::Xccm => "XCCM",
        ViewPosition::Specimen => "SPECIMEN",
        ViewPosition::Unknown => "UNKNOWN",
    }
}

fn consistent_code<'a>(
    values: impl Iterator<Item = &'a str>,
    name: &str,
) -> std::result::Result<String, String> {
    let normalized: BTreeSet<String> = values
        .map(|value| value.trim().to_ascii_uppercase())
        .filter(|value| !value.is_empty())
        .collect();
    match normalized.len() {
        0 => Err(format!("missing {}", name)),
        1 => Ok(normalized.into_iter().next().unwrap()),
        _ => Err(format!("mixed {} values", name)),
    }
}

fn common_relative_parent(items: &[DicomFileInfo]) -> String {
    let parent_parts: Vec<Vec<String>> = items
        .iter()
        .map(|info| {
            info.relative_path
                .parent()
                .map(|parent| {
                    parent
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_else(Vec::new)
        })
        .collect();

    if parent_parts.is_empty() {
        return String::new();
    }

    let first = &parent_parts[0];
    let mut common_len = first.len();
    for parts in &parent_parts[1..] {
        common_len = common_len.min(parts.len());
        for index in 0..common_len {
            if first[index] != parts[index] {
                common_len = index;
                break;
            }
        }
    }

    first[..common_len].join("/")
}

fn series_output_path(output_root: &Path, series: &DbtSeriesFinding) -> PathBuf {
    let safe_series_uid = series
        .series_instance_uid
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    let file_name = format!("dbt_{}.dcm", safe_series_uid);
    if series.relative_parent.is_empty() {
        output_root.join(file_name)
    } else {
        output_root.join(&series.relative_parent).join(file_name)
    }
}

fn plan_copy_file(
    input: &Path,
    output: &Path,
    source_report_path: &str,
    relative_path: &str,
) -> PlannedCopy {
    let source_path = input.join(relative_path);
    let output_path = output.join(relative_path);
    PlannedCopy {
        source_path,
        output_path: output_path.clone(),
        report: DbtCopiedFile {
            source_path: source_report_path.to_string(),
            output_path: output_path.display().to_string(),
        },
    }
}

fn preflight_output_paths(
    converted_series: &[DbtConvertedSeries],
    planned_copies: &[PlannedCopy],
    force: bool,
) -> Result<()> {
    let mut planned_paths = BTreeSet::new();
    for series in converted_series {
        preflight_output_path(Path::new(&series.output_path), force, &mut planned_paths)?;
    }
    for copy in planned_copies {
        preflight_output_path(&copy.output_path, force, &mut planned_paths)?;
    }
    Ok(())
}

fn preflight_output_path(
    path: &Path,
    force: bool,
    planned_paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    if !planned_paths.insert(path.to_path_buf()) {
        return Err(MammocatError::IoError(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} is planned more than once", path.display()),
        )));
    }
    if path.exists() && !path.is_file() {
        return Err(MammocatError::IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a file", path.display()),
        )));
    }
    ensure_can_write(path, force)
}

fn combine_series(input: &Path, series: &DbtSeriesFinding, output_path: &Path) -> Result<()> {
    let mut first_object = None;
    let mut pixel_data_ranges = Vec::with_capacity(series.source_paths.len());
    let mut shared_metadata = None;
    let mut frame_metadata = Vec::with_capacity(series.source_paths.len());

    for source in &series.source_paths {
        let source_path = input.join(source);
        let dcm = OpenFileOptions::new()
            .read_until(PIXEL_DATA_TAG)
            .open_file(&source_path)?;
        let current_shared = extract_shared_functional_metadata(&dcm, &source_path)?;
        if let Some(expected) = &shared_metadata {
            if !shared_functional_metadata_matches(expected, &current_shared) {
                return Err(MammocatError::ExtractionError(format!(
                    "inconsistent functional-group metadata in {}",
                    source_path.display()
                )));
            }
        } else {
            shared_metadata = Some(current_shared);
        }
        frame_metadata.push(extract_source_frame_metadata(&dcm, &source_path)?);

        let expected_len = expected_frame_pixel_bytes(&dcm, &source_path)?;
        let pixel_data_range = locate_pixel_data_range(&source_path)?;
        if pixel_data_range.length != expected_len as u64 {
            return Err(MammocatError::ExtractionError(format!(
                "PixelData length in {} is {}; expected {} bytes from image geometry",
                source_path.display(),
                pixel_data_range.length,
                expected_len
            )));
        }
        pixel_data_ranges.push(pixel_data_range);

        if first_object.is_none() {
            first_object = Some(dcm.into_inner());
        }
    }

    let mut obj = first_object
        .ok_or_else(|| MammocatError::ExtractionError("DBT series has no slices".to_string()))?;
    let shared_metadata = shared_metadata
        .ok_or_else(|| MammocatError::ExtractionError("DBT series has no metadata".to_string()))?;
    let sop_instance_uid = generate_uid();

    obj.put(DataElement::new(
        tags::SOP_CLASS_UID,
        VR::UI,
        BREAST_TOMOSYNTHESIS_SOP_CLASS_UID,
    ));
    obj.put(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        sop_instance_uid.as_str(),
    ));
    obj.put(DataElement::new(tags::MODALITY, VR::CS, "MG"));
    obj.put(DataElement::new(
        tags::IMAGE_TYPE,
        VR::CS,
        PrimitiveValue::Strs(
            vec![
                "DERIVED".to_string(),
                "PRIMARY".to_string(),
                "TOMOSYNTHESIS".to_string(),
                "NONE".to_string(),
            ]
            .into(),
        ),
    ));
    obj.put(DataElement::new(
        tags::CONTENT_QUALIFICATION,
        VR::CS,
        "PRODUCT",
    ));
    obj.put(DataElement::new(
        tags::VOLUMETRIC_PROPERTIES,
        VR::CS,
        "VOLUME",
    ));
    obj.put(DataElement::new(
        tags::VOLUME_BASED_CALCULATION_TECHNIQUE,
        VR::CS,
        "TOMOSYNTHESIS",
    ));
    obj.put(DataElement::new(
        tags::PIXEL_PRESENTATION,
        VR::CS,
        "MONOCHROME",
    ));
    obj.put(DataElement::new(
        tags::PRESENTATION_LUT_SHAPE,
        VR::CS,
        "IDENTITY",
    ));
    obj.put(DataElement::new(
        tags::BURNED_IN_ANNOTATION,
        VR::CS,
        shared_metadata.burned_in_annotation.as_str(),
    ));
    obj.put(DataElement::new(
        tags::LOSSY_IMAGE_COMPRESSION,
        VR::CS,
        shared_metadata.lossy_image_compression.as_str(),
    ));
    obj.put(DataElement::new(
        tags::BREAST_IMPLANT_PRESENT,
        VR::CS,
        shared_metadata.breast_implant_present.as_str(),
    ));
    obj.put(DataElement::new(
        tags::FRAME_OF_REFERENCE_UID,
        VR::UI,
        shared_metadata.frame_of_reference_uid.as_str(),
    ));
    obj.put(DataElement::new(
        tags::NUMBER_OF_FRAMES,
        VR::IS,
        series.frame_count.to_string(),
    ));
    obj.put(DataElement::new(
        tags::VIEW_POSITION,
        VR::CS,
        series.view_position.as_str(),
    ));
    obj.put(shared_metadata.view_code_sequence.clone());
    if obj.element(tags::ACQUISITION_CONTEXT_SEQUENCE).is_err() {
        obj.put(sequence_element(
            tags::ACQUISITION_CONTEXT_SEQUENCE,
            Vec::new(),
        ));
    }
    obj.put(build_shared_functional_groups(&shared_metadata));
    obj.put(build_per_frame_functional_groups(&frame_metadata)?);
    obj.remove_element(tags::SLICE_LOCATION);
    obj.remove_element(tags::IMAGE_POSITION_PATIENT);
    obj.remove_element(tags::IMAGE_ORIENTATION_PATIENT);
    obj.remove_element(tags::PIXEL_SPACING);
    obj.remove_element(tags::SLICE_THICKNESS);
    obj.remove_element(tags::SPACING_BETWEEN_SLICES);
    obj.remove_element(tags::WINDOW_CENTER);
    obj.remove_element(tags::WINDOW_WIDTH);
    obj.remove_element(tags::WINDOW_CENTER_WIDTH_EXPLANATION);
    obj.remove_element(tags::VOILUT_FUNCTION);
    obj.remove_element(tags::RESCALE_INTERCEPT);
    obj.remove_element(tags::RESCALE_SLOPE);
    obj.remove_element(tags::RESCALE_TYPE);
    obj.remove_element(tags::ANATOMIC_REGION_SEQUENCE);
    obj.remove_element(tags::VIEW_POSITION);
    obj.remove_element(tags::IMAGE_LATERALITY);
    obj.remove_element(tags::LATERALITY);

    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(BREAST_TOMOSYNTHESIS_SOP_CLASS_UID)
                .media_storage_sop_instance_uid(sop_instance_uid),
        )
        .map_err(|e| MammocatError::DicomError(format!("failed to build output meta: {}", e)))?;
    write_dicom_atomic_streaming(&file_obj, &pixel_data_ranges, output_path)
}

fn locate_pixel_data_range(path: &Path) -> Result<PixelDataRange> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut prefix = [0_u8; 132];
    let prefix_len = reader.read(&mut prefix)?;
    let dataset_start = if prefix_len >= prefix.len() && &prefix[128..] == b"DICM" {
        128
    } else {
        0
    };
    reader.seek(SeekFrom::Start(dataset_start))?;

    let meta = FileMetaTable::from_reader(&mut reader)
        .map_err(|source| MammocatError::DicomError(source.to_string()))?;
    let transfer_syntax = TransferSyntaxRegistry
        .get(meta.transfer_syntax())
        .ok_or_else(|| {
            MammocatError::DicomError(format!(
                "unsupported transfer syntax {} in {}",
                meta.transfer_syntax(),
                path.display()
            ))
        })?;
    let mut dataset = LazyDataSetReader::new_with_ts(reader, transfer_syntax)
        .map_err(|source| MammocatError::DicomError(source.to_string()))?;
    let mut pixel_length = None;

    while let Some(token) = dataset.advance() {
        let token = token.map_err(|source| MammocatError::DicomError(source.to_string()))?;
        match token {
            LazyDataToken::ElementHeader(header) if header.tag == PIXEL_DATA_TAG => {
                pixel_length = header.len.get().map(u64::from);
            }
            LazyDataToken::LazyValue { decoder, .. } if pixel_length.is_some() => {
                return Ok(PixelDataRange {
                    path: path.to_path_buf(),
                    offset: decoder.position(),
                    length: pixel_length.unwrap_or_default(),
                });
            }
            LazyDataToken::PixelSequenceStart => {
                return Err(MammocatError::ExtractionError(format!(
                    "encapsulated PixelData is unsupported in {}",
                    path.display()
                )));
            }
            lazy @ (LazyDataToken::LazyValue { .. } | LazyDataToken::LazyItemValue { .. }) => {
                lazy.skip()
                    .map_err(|source| MammocatError::DicomError(source.to_string()))?;
            }
            _ => {}
        }
    }

    Err(MammocatError::ExtractionError(format!(
        "missing PixelData in {}",
        path.display()
    )))
}

fn write_dicom_atomic_streaming(
    obj: &dicom_object::FileDicomObject<InMemDicomObject>,
    pixel_data_ranges: &[PixelDataRange],
    output_path: &Path,
) -> Result<()> {
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let total_length = pixel_data_ranges.iter().try_fold(0_u64, |total, range| {
        total.checked_add(range.length).ok_or_else(|| {
            MammocatError::ExtractionError("combined PixelData length overflows u64".to_string())
        })
    })?;
    let encoded_length = u32::try_from(total_length).map_err(|_| {
        MammocatError::ExtractionError(format!(
            "combined PixelData length {total_length} exceeds DICOM defined-length limit"
        ))
    })?;
    let temp_path = temp_path_for(output_path);
    obj.write_to_file(&temp_path)
        .map_err(|source| MammocatError::DicomError(format!("failed to write DICOM: {source}")))?;

    let mut output = OpenOptions::new().append(true).open(&temp_path)?;
    output.write_all(&PIXEL_DATA_TAG.0.to_le_bytes())?;
    output.write_all(&PIXEL_DATA_TAG.1.to_le_bytes())?;
    output.write_all(b"OW")?;
    output.write_all(&[0_u8; 2])?;
    output.write_all(&encoded_length.to_le_bytes())?;
    for range in pixel_data_ranges {
        let mut input = File::open(&range.path)?;
        input.seek(SeekFrom::Start(range.offset))?;
        let copied = std::io::copy(&mut input.take(range.length), &mut output)?;
        if copied != range.length {
            return Err(MammocatError::ExtractionError(format!(
                "PixelData in {} ended after {copied} of {} bytes",
                range.path.display(),
                range.length
            )));
        }
    }
    output.flush()?;
    drop(output);
    fs::rename(temp_path, output_path)?;
    Ok(())
}

fn extract_shared_functional_metadata(
    dcm: &FileDicomObject<InMemDicomObject>,
    source_path: &Path,
) -> Result<DbtSharedFunctionalMetadata> {
    let pixel_spacing =
        required_multi_string(dcm, tags::PIXEL_SPACING, "PixelSpacing", source_path)?;
    if pixel_spacing.len() != 2 {
        return Err(invalid_value_count(
            "PixelSpacing",
            2,
            pixel_spacing.len(),
            source_path,
        ));
    }
    validate_numeric_values("PixelSpacing", &pixel_spacing, true, source_path)?;

    let image_orientation = required_multi_string(
        dcm,
        tags::IMAGE_ORIENTATION_PATIENT,
        "ImageOrientationPatient",
        source_path,
    )?;
    if image_orientation.len() != 6 {
        return Err(invalid_value_count(
            "ImageOrientationPatient",
            6,
            image_orientation.len(),
            source_path,
        ));
    }
    validate_numeric_values(
        "ImageOrientationPatient",
        &image_orientation,
        false,
        source_path,
    )?;

    let rescale_intercept = required_string(
        dcm,
        tags::RESCALE_INTERCEPT,
        "RescaleIntercept",
        source_path,
    )?;
    let rescale_slope = required_string(dcm, tags::RESCALE_SLOPE, "RescaleSlope", source_path)?;
    let rescale_type = required_string(dcm, tags::RESCALE_TYPE, "RescaleType", source_path)?;
    if rescale_intercept.parse::<f64>().ok() != Some(0.0)
        || rescale_slope.parse::<f64>().ok() != Some(1.0)
        || !rescale_type.eq_ignore_ascii_case("US")
    {
        return Err(MammocatError::ExtractionError(format!(
            "non-identity pixel value transformation in {}",
            source_path.display()
        )));
    }

    let slice_thickness =
        required_string(dcm, tags::SLICE_THICKNESS, "SliceThickness", source_path)?;
    validate_numeric_values(
        "SliceThickness",
        std::slice::from_ref(&slice_thickness),
        true,
        source_path,
    )?;
    let window_center =
        required_multi_string(dcm, tags::WINDOW_CENTER, "WindowCenter", source_path)?;
    validate_numeric_values("WindowCenter", &window_center, false, source_path)?;
    let window_width = required_multi_string(dcm, tags::WINDOW_WIDTH, "WindowWidth", source_path)?;
    validate_numeric_values("WindowWidth", &window_width, true, source_path)?;
    if window_center.len() != window_width.len() {
        return Err(MammocatError::ExtractionError(format!(
            "WindowCenter and WindowWidth in {} have different value counts",
            source_path.display()
        )));
    }

    let frame_laterality = get_string(dcm, tags::IMAGE_LATERALITY)
        .or_else(|| get_string(dcm, tags::LATERALITY))
        .ok_or_else(|| {
            MammocatError::ExtractionError(format!(
                "missing ImageLaterality or Laterality in {}",
                source_path.display()
            ))
        })?;
    let frame_laterality = normalize_frame_laterality(&frame_laterality, source_path)?;

    let breast_implant_present = required_string(
        dcm,
        tags::BREAST_IMPLANT_PRESENT,
        "BreastImplantPresent",
        source_path,
    )?;
    validate_enumerated_value(
        "BreastImplantPresent",
        &breast_implant_present,
        &["YES", "NO"],
        source_path,
    )?;
    let burned_in_annotation = required_string(
        dcm,
        tags::BURNED_IN_ANNOTATION,
        "BurnedInAnnotation",
        source_path,
    )?;
    validate_enumerated_value(
        "BurnedInAnnotation",
        &burned_in_annotation,
        &["YES", "NO"],
        source_path,
    )?;
    let lossy_image_compression =
        get_string(dcm, tags::LOSSY_IMAGE_COMPRESSION).unwrap_or_else(|| "00".to_string());
    validate_enumerated_value(
        "LossyImageCompression",
        &lossy_image_compression,
        &["00", "01"],
        source_path,
    )?;

    Ok(DbtSharedFunctionalMetadata {
        pixel_spacing,
        slice_thickness,
        image_orientation,
        frame_of_reference_uid: required_string(
            dcm,
            tags::FRAME_OF_REFERENCE_UID,
            "FrameOfReferenceUID",
            source_path,
        )?,
        window_center,
        window_width,
        anatomic_region_sequence: required_element(
            dcm,
            tags::ANATOMIC_REGION_SEQUENCE,
            "AnatomicRegionSequence",
            source_path,
        )?,
        anatomic_region_signature: required_code_sequence_signature(
            dcm,
            tags::ANATOMIC_REGION_SEQUENCE,
            "AnatomicRegionSequence",
            source_path,
        )?,
        view_code_sequence: normalized_view_code_sequence(dcm, source_path)?,
        view_code_signature: required_code_sequence_signature(
            dcm,
            tags::VIEW_CODE_SEQUENCE,
            "ViewCodeSequence",
            source_path,
        )?,
        frame_laterality,
        breast_implant_present,
        burned_in_annotation,
        lossy_image_compression,
    })
}

fn shared_functional_metadata_matches(
    left: &DbtSharedFunctionalMetadata,
    right: &DbtSharedFunctionalMetadata,
) -> bool {
    numeric_values_match(&left.pixel_spacing, &right.pixel_spacing)
        && numeric_values_match(
            std::slice::from_ref(&left.slice_thickness),
            std::slice::from_ref(&right.slice_thickness),
        )
        && numeric_values_match(&left.image_orientation, &right.image_orientation)
        && left.frame_of_reference_uid == right.frame_of_reference_uid
        && numeric_values_match(&left.window_center, &right.window_center)
        && numeric_values_match(&left.window_width, &right.window_width)
        && left.anatomic_region_signature == right.anatomic_region_signature
        && left.view_code_signature == right.view_code_signature
        && left.frame_laterality == right.frame_laterality
        && left.breast_implant_present == right.breast_implant_present
        && left.burned_in_annotation == right.burned_in_annotation
        && left.lossy_image_compression == right.lossy_image_compression
}

fn extract_source_frame_metadata(
    dcm: &FileDicomObject<InMemDicomObject>,
    source_path: &Path,
) -> Result<DbtSourceFrameMetadata> {
    let image_position = required_multi_string(
        dcm,
        tags::IMAGE_POSITION_PATIENT,
        "ImagePositionPatient",
        source_path,
    )?;
    if image_position.len() != 3 {
        return Err(invalid_value_count(
            "ImagePositionPatient",
            3,
            image_position.len(),
            source_path,
        ));
    }
    validate_numeric_values("ImagePositionPatient", &image_position, false, source_path)?;

    Ok(DbtSourceFrameMetadata {
        image_position,
        source_sop_class_uid: required_string(
            dcm,
            tags::SOP_CLASS_UID,
            "SOPClassUID",
            source_path,
        )?,
        source_sop_instance_uid: required_string(
            dcm,
            tags::SOP_INSTANCE_UID,
            "SOPInstanceUID",
            source_path,
        )?,
    })
}

fn build_shared_functional_groups(
    metadata: &DbtSharedFunctionalMetadata,
) -> DataElement<InMemDicomObject> {
    let pixel_measures_item = InMemDicomObject::from_element_iter([
        multi_string_element(tags::PIXEL_SPACING, VR::DS, &metadata.pixel_spacing),
        DataElement::new(
            tags::SLICE_THICKNESS,
            VR::DS,
            metadata.slice_thickness.as_str(),
        ),
    ]);
    let plane_orientation_item = InMemDicomObject::from_element_iter([multi_string_element(
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        &metadata.image_orientation,
    )]);

    let mut frame_anatomy_item = InMemDicomObject::new_empty();
    frame_anatomy_item.put(DataElement::new(
        tags::FRAME_LATERALITY,
        VR::CS,
        metadata.frame_laterality.as_str(),
    ));
    frame_anatomy_item.put(metadata.anatomic_region_sequence.clone());

    let pixel_value_item = InMemDicomObject::from_element_iter([
        DataElement::new(tags::RESCALE_INTERCEPT, VR::DS, "0"),
        DataElement::new(tags::RESCALE_SLOPE, VR::DS, "1"),
        DataElement::new(tags::RESCALE_TYPE, VR::LO, "US"),
    ]);
    let frame_voi_item = InMemDicomObject::from_element_iter([
        multi_string_element(tags::WINDOW_CENTER, VR::DS, &metadata.window_center),
        multi_string_element(tags::WINDOW_WIDTH, VR::DS, &metadata.window_width),
    ]);

    let shared_item = InMemDicomObject::from_element_iter([
        sequence_element(tags::PIXEL_MEASURES_SEQUENCE, vec![pixel_measures_item]),
        sequence_element(
            tags::PLANE_ORIENTATION_SEQUENCE,
            vec![plane_orientation_item],
        ),
        sequence_element(tags::FRAME_ANATOMY_SEQUENCE, vec![frame_anatomy_item]),
        sequence_element(
            tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE,
            vec![pixel_value_item],
        ),
        sequence_element(tags::FRAME_VOILUT_SEQUENCE, vec![frame_voi_item]),
    ]);

    sequence_element(tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE, vec![shared_item])
}

fn build_per_frame_functional_groups(
    frames: &[DbtSourceFrameMetadata],
) -> Result<DataElement<InMemDicomObject>> {
    let mut items = Vec::with_capacity(frames.len());
    for (index, frame) in frames.iter().enumerate() {
        let frame_number = u32::try_from(index + 1).map_err(|_| {
            MammocatError::ExtractionError("DBT frame count exceeds u32".to_string())
        })?;
        let frame_content_item = InMemDicomObject::from_element_iter([
            DataElement::new(tags::STACK_ID, VR::SH, "1"),
            DataElement::new(
                tags::IN_STACK_POSITION_NUMBER,
                VR::UL,
                PrimitiveValue::from(frame_number),
            ),
        ]);
        let plane_position_item = InMemDicomObject::from_element_iter([multi_string_element(
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            &frame.image_position,
        )]);
        let frame_type_item = InMemDicomObject::from_element_iter([
            multi_string_element(
                tags::FRAME_TYPE,
                VR::CS,
                &[
                    "DERIVED".to_string(),
                    "PRIMARY".to_string(),
                    "TOMOSYNTHESIS".to_string(),
                    "NONE".to_string(),
                ],
            ),
            DataElement::new(tags::PIXEL_PRESENTATION, VR::CS, "MONOCHROME"),
            DataElement::new(tags::VOLUMETRIC_PROPERTIES, VR::CS, "VOLUME"),
            DataElement::new(
                tags::VOLUME_BASED_CALCULATION_TECHNIQUE,
                VR::CS,
                "TOMOSYNTHESIS",
            ),
        ]);
        let source_image_item = InMemDicomObject::from_element_iter([
            DataElement::new(
                tags::REFERENCED_SOP_CLASS_UID,
                VR::UI,
                frame.source_sop_class_uid.as_str(),
            ),
            DataElement::new(
                tags::REFERENCED_SOP_INSTANCE_UID,
                VR::UI,
                frame.source_sop_instance_uid.as_str(),
            ),
            sequence_element(
                tags::PURPOSE_OF_REFERENCE_CODE_SEQUENCE,
                vec![code_item(
                    "121322",
                    "DCM",
                    "Source image for image processing operation",
                )],
            ),
            DataElement::new(tags::SPATIAL_LOCATIONS_PRESERVED, VR::CS, "YES"),
        ]);
        let derivation_item = InMemDicomObject::from_element_iter([
            DataElement::new(
                tags::DERIVATION_DESCRIPTION,
                VR::ST,
                "Combined single-frame slices into a multi-frame image without changing pixels",
            ),
            sequence_element(
                tags::DERIVATION_CODE_SEQUENCE,
                vec![code_item(
                    "MCAT-MULTIFRAME",
                    "99MAMMOCAT",
                    "Combined into multi-frame image",
                )],
            ),
            sequence_element(tags::SOURCE_IMAGE_SEQUENCE, vec![source_image_item]),
        ]);

        items.push(InMemDicomObject::from_element_iter([
            sequence_element(tags::FRAME_CONTENT_SEQUENCE, vec![frame_content_item]),
            sequence_element(tags::PLANE_POSITION_SEQUENCE, vec![plane_position_item]),
            sequence_element(tags::X_RAY3_D_FRAME_TYPE_SEQUENCE, vec![frame_type_item]),
            sequence_element(tags::DERIVATION_IMAGE_SEQUENCE, vec![derivation_item]),
        ]));
    }

    Ok(sequence_element(
        tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
        items,
    ))
}

fn sequence_element(tag: Tag, items: Vec<InMemDicomObject>) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, VR::SQ, DataSetSequence::from(items))
}

fn multi_string_element(tag: Tag, vr: VR, values: &[String]) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, PrimitiveValue::Strs(values.to_vec().into()))
}

fn code_item(code_value: &str, scheme: &str, meaning: &str) -> InMemDicomObject {
    InMemDicomObject::from_element_iter([
        DataElement::new(tags::CODE_VALUE, VR::SH, code_value),
        DataElement::new(tags::CODING_SCHEME_DESIGNATOR, VR::SH, scheme),
        DataElement::new(tags::CODE_MEANING, VR::LO, meaning),
    ])
}

fn required_string(
    dcm: &impl DicomObject,
    tag: Tag,
    name: &str,
    source_path: &Path,
) -> Result<String> {
    get_string(dcm, tag).ok_or_else(|| {
        MammocatError::ExtractionError(format!("missing {name} in {}", source_path.display()))
    })
}

fn required_multi_string(
    dcm: &impl DicomObject,
    tag: Tag,
    name: &str,
    source_path: &Path,
) -> Result<Vec<String>> {
    let values = get_multi_string(dcm, tag);
    if values.is_empty() {
        return Err(MammocatError::ExtractionError(format!(
            "missing {name} in {}",
            source_path.display()
        )));
    }
    Ok(values)
}

fn required_element(
    dcm: &FileDicomObject<InMemDicomObject>,
    tag: Tag,
    name: &str,
    source_path: &Path,
) -> Result<DataElement<InMemDicomObject>> {
    dcm.element(tag).cloned().map_err(|_| {
        MammocatError::ExtractionError(format!("missing {name} in {}", source_path.display()))
    })
}

fn required_code_sequence_signature(
    dcm: &FileDicomObject<InMemDicomObject>,
    tag: Tag,
    name: &str,
    source_path: &Path,
) -> Result<Vec<CodeSequenceSignature>> {
    let element = dcm.element(tag).map_err(|_| {
        MammocatError::ExtractionError(format!("missing {name} in {}", source_path.display()))
    })?;
    let signature = code_sequence_signature(element);
    if signature.is_empty() {
        return Err(MammocatError::ExtractionError(format!(
            "empty {name} in {}",
            source_path.display()
        )));
    }
    Ok(signature)
}

fn normalized_view_code_sequence(
    dcm: &FileDicomObject<InMemDicomObject>,
    source_path: &Path,
) -> Result<DataElement<InMemDicomObject>> {
    let element = dcm.element(tags::VIEW_CODE_SEQUENCE).map_err(|_| {
        MammocatError::ExtractionError(format!(
            "missing ViewCodeSequence in {}",
            source_path.display()
        ))
    })?;
    let mut items = element
        .items()
        .map(|items| items.to_vec())
        .unwrap_or_default();
    if items.len() != 1 {
        return Err(MammocatError::ExtractionError(format!(
            "ViewCodeSequence in {} has {} items; expected 1",
            source_path.display(),
            items.len()
        )));
    }
    if items[0].element(tags::VIEW_MODIFIER_CODE_SEQUENCE).is_err() {
        items[0].put(sequence_element(
            tags::VIEW_MODIFIER_CODE_SEQUENCE,
            Vec::new(),
        ));
    }
    Ok(sequence_element(tags::VIEW_CODE_SEQUENCE, items))
}

fn code_sequence_signature(element: &DataElement<InMemDicomObject>) -> Vec<CodeSequenceSignature> {
    element
        .items()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let nested = [
                        tags::ANATOMIC_REGION_MODIFIER_SEQUENCE,
                        tags::PRIMARY_ANATOMIC_STRUCTURE_SEQUENCE,
                        tags::PRIMARY_ANATOMIC_STRUCTURE_MODIFIER_SEQUENCE,
                        tags::VIEW_MODIFIER_CODE_SEQUENCE,
                    ]
                    .into_iter()
                    .filter_map(|nested_tag| item.element(nested_tag).ok())
                    .flat_map(code_sequence_signature)
                    .collect();
                    CodeSequenceSignature {
                        code_value: get_string(item, tags::CODE_VALUE),
                        coding_scheme_designator: get_string(item, tags::CODING_SCHEME_DESIGNATOR),
                        code_meaning: get_string(item, tags::CODE_MEANING),
                        nested,
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn validate_numeric_values(
    name: &str,
    values: &[String],
    require_positive: bool,
    source_path: &Path,
) -> Result<()> {
    for value in values {
        let parsed = value.parse::<f64>().map_err(|_| {
            MammocatError::ExtractionError(format!(
                "invalid {name} value in {}",
                source_path.display()
            ))
        })?;
        if !parsed.is_finite() || (require_positive && parsed <= 0.0) {
            return Err(MammocatError::ExtractionError(format!(
                "invalid {name} value in {}",
                source_path.display()
            )));
        }
    }
    Ok(())
}

fn numeric_values_match(left: &[String], right: &[String]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            match (left.parse::<f64>(), right.parse::<f64>()) {
                (Ok(left), Ok(right)) => left == right,
                _ => false,
            }
        })
}

fn validate_enumerated_value(
    name: &str,
    value: &str,
    allowed: &[&str],
    source_path: &Path,
) -> Result<()> {
    if allowed
        .iter()
        .any(|allowed| value.eq_ignore_ascii_case(allowed))
    {
        Ok(())
    } else {
        Err(MammocatError::ExtractionError(format!(
            "invalid {name} value in {}",
            source_path.display()
        )))
    }
}

fn normalize_frame_laterality(value: &str, source_path: &Path) -> Result<String> {
    let normalized = match value.trim().to_ascii_uppercase().as_str() {
        "L" | "LEFT" => "L",
        "R" | "RIGHT" => "R",
        "B" | "BILATERAL" => "B",
        "U" | "UNKNOWN" | "NONE" => "U",
        _ => {
            return Err(MammocatError::ExtractionError(format!(
                "invalid frame laterality in {}",
                source_path.display()
            )));
        }
    };
    Ok(normalized.to_string())
}

fn invalid_value_count(
    name: &str,
    expected: usize,
    actual: usize,
    source_path: &Path,
) -> MammocatError {
    MammocatError::ExtractionError(format!(
        "{name} in {} has {actual} values; expected {expected}",
        source_path.display()
    ))
}

fn copy_file_atomic(source: &Path, output_path: &Path) -> Result<()> {
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp_path = temp_path_for(output_path);
    fs::copy(source, &temp_path)?;
    fs::rename(temp_path, output_path)?;
    Ok(())
}

fn temp_path_for(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "output".into());
    path.with_file_name(format!(".{}.tmp", file_name))
}

fn ensure_can_write(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        return Err(MammocatError::IoError(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "{} already exists; pass --force to overwrite",
                path.display()
            ),
        )));
    }
    Ok(())
}

fn generate_uid() -> String {
    format!("2.25.{}", Uuid::new_v4().as_u128())
}

fn expected_frame_pixel_bytes(dcm: &impl DicomObject, source_path: &Path) -> Result<usize> {
    let rows = required_u16(dcm, tags::ROWS, "Rows", source_path)? as usize;
    let columns = required_u16(dcm, tags::COLUMNS, "Columns", source_path)? as usize;
    let samples_per_pixel =
        required_u16(dcm, tags::SAMPLES_PER_PIXEL, "SamplesPerPixel", source_path)? as usize;
    let bits_allocated =
        required_u16(dcm, tags::BITS_ALLOCATED, "BitsAllocated", source_path)? as usize;

    if !bits_allocated.is_multiple_of(8) {
        return Err(MammocatError::ExtractionError(format!(
            "BitsAllocated in {} is {}; expected whole-byte native pixels",
            source_path.display(),
            bits_allocated
        )));
    }

    rows.checked_mul(columns)
        .and_then(|value| value.checked_mul(samples_per_pixel))
        .and_then(|value| value.checked_mul(bits_allocated / 8))
        .ok_or_else(|| {
            MammocatError::ExtractionError(format!(
                "pixel byte length overflows usize for {}",
                source_path.display()
            ))
        })
}

fn required_u16(dcm: &impl DicomObject, tag: Tag, name: &str, source_path: &Path) -> Result<u16> {
    get_u16(dcm, tag).ok_or_else(|| {
        MammocatError::ExtractionError(format!("missing {} in {}", name, source_path.display()))
    })
}

fn sort_frames(items: &mut [DicomFileInfo]) -> std::result::Result<(), String> {
    if items.iter().all(|item| item.instance_number.is_some()) {
        items.sort_by_key(|item| item.instance_number.unwrap_or(i32::MAX));
        let instance_numbers = items
            .iter()
            .map(|item| {
                item.instance_number
                    .expect("all instance numbers were checked")
            })
            .collect::<Vec<_>>();
        return validate_contiguous_instance_numbers(&instance_numbers);
    }

    if items.iter().all(|item| item.image_position_z.is_some()) {
        items.sort_by(|a, b| {
            a.image_position_z
                .expect("all z positions were checked")
                .total_cmp(&b.image_position_z.expect("all z positions were checked"))
        });
        let positions = items
            .iter()
            .map(|item| item.image_position_z.expect("all z positions were checked"))
            .collect::<Vec<_>>();
        if positions.iter().any(|position| !position.is_finite()) {
            return Err("non-finite ImagePositionPatient z value in DBT series".to_string());
        }
        if positions.windows(2).any(|window| window[0] == window[1]) {
            return Err("duplicate ImagePositionPatient z values in DBT series".to_string());
        }
        return Ok(());
    }

    Err("missing InstanceNumber and unambiguous ImagePositionPatient fallback".to_string())
}

fn get_string(dcm: &impl DicomObject, tag: Tag) -> Option<String> {
    dcm.attr_opt(tag)
        .ok()
        .flatten()
        .and_then(|attr| {
            attr.to_str()
                .ok()
                .map(|value| value.trim_end_matches('\0').trim().to_string())
        })
        .filter(|value| !value.is_empty())
}

fn get_multi_string(dcm: &impl DicomObject, tag: Tag) -> Vec<String> {
    dcm.attr_opt(tag)
        .ok()
        .flatten()
        .and_then(|attr| {
            let primitive = attr.to_primitive_value().ok()?;
            let values = primitive.to_multi_str();
            Some(
                values
                    .iter()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .collect(),
            )
        })
        .unwrap_or_default()
}

fn get_i32(dcm: &impl DicomObject, tag: Tag) -> Option<i32> {
    dcm.attr_opt(tag)
        .ok()
        .flatten()
        .and_then(|attr| attr.to_i32().ok())
}

fn get_u16(dcm: &impl DicomObject, tag: Tag) -> Option<u16> {
    dcm.attr_opt(tag)
        .ok()
        .flatten()
        .and_then(|attr| attr.to_u16().ok())
}

fn get_image_position_z(dcm: &impl DicomObject) -> Option<f64> {
    dcm.attr_opt(tags::IMAGE_POSITION_PATIENT)
        .ok()
        .flatten()
        .and_then(|attr| {
            let primitive = attr.to_primitive_value().ok()?;
            let values = primitive.to_multi_float64().ok()?;
            values.get(2).copied()
        })
}

fn string_eq(value: &Option<String>, expected: &str) -> bool {
    value
        .as_deref()
        .map(|value| value.eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

fn relative_string(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_object::open_file;
    use tempfile::tempdir;

    const STUDY_UID: &str = "1.2.826.0.1.3680043.10.100.1";
    const SERIES_UID: &str = "1.2.826.0.1.3680043.10.100.2";
    const OTHER_SERIES_UID: &str = "1.2.826.0.1.3680043.10.100.3";
    const ROWS: u16 = 2;
    const COLUMNS: u16 = 2;
    const BYTES_PER_FRAME: usize = ROWS as usize * COLUMNS as usize * 2;

    #[test]
    fn incomplete_geometry_does_not_expand_independent_keys() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("frame.dcm");
        write_test_slice(&path, SERIES_UID, 1, ROWS, frame_bytes(1, BYTES_PER_FRAME));
        let dcm = open_file(&path).unwrap();
        let mut infos = Vec::new();
        for n in 1..=16 {
            for key in 0..4 {
                let mut info = dicom_info_from_file(temp.path(), &path, &dcm);
                info.relative_path = PathBuf::from(format!("{n}-{key}"));
                info.rows = (key == 0).then_some(n);
                info.columns = (key == 1).then_some(n);
                info.reference_uid = (key == 2).then(|| format!("1.2.3.{n}"));
                if key == 3 {
                    info.frame_stacks.push(("1.2.3.5".into(), n.to_string()));
                }
                info.instance_number = Some(n.into());
                infos.push(info);
            }
        }
        let mut paths = BTreeSet::new();
        assert!(!mark_geometry(
            &infos.iter().collect::<Vec<_>>(),
            &mut paths
        ));
        mark_stack_members(infos.iter().collect(), &mut paths);
        assert_eq!(paths.len(), infos.len());
    }

    #[test]
    fn staging_uses_existing_output_filesystem() {
        let temp = tempdir().unwrap();
        let output_root = temp.path().join("output");
        fs::create_dir(&output_root).unwrap();

        let staging = StagingDirectory::create(&output_root).unwrap();

        assert_eq!(staging.root.parent(), Some(output_root.as_path()));
    }

    #[test]
    fn write_combined_dbt_series_converts_requested_series_in_mammocat_order() {
        let temp = tempdir().unwrap();
        let input = temp.path().join("input");
        let output = temp.path().join("output").join("combined.dcm");
        fs::create_dir_all(input.join("study")).unwrap();

        write_test_slice(
            &input.join("study/z_instance_1.dcm"),
            SERIES_UID,
            1,
            ROWS,
            frame_bytes(1, BYTES_PER_FRAME),
        );
        write_test_slice(
            &input.join("study/a_instance_2.dcm"),
            SERIES_UID,
            2,
            ROWS,
            frame_bytes(2, BYTES_PER_FRAME),
        );
        write_test_slice(
            &input.join("study/unrelated_series.dcm"),
            OTHER_SERIES_UID,
            1,
            ROWS,
            frame_bytes(9, BYTES_PER_FRAME),
        );

        let scan = scan_dbt_study(&input, DbtScanOptions).unwrap();
        let series = scan
            .conversion_needed_series
            .iter()
            .find(|series| series.series_instance_uid == SERIES_UID)
            .unwrap();
        assert_eq!(
            series.source_paths,
            vec!["study/z_instance_1.dcm", "study/a_instance_2.dcm"]
        );

        let converted = write_combined_dbt_series(&input, series, &output).unwrap();

        assert_eq!(converted.study_instance_uid, STUDY_UID);
        assert_eq!(converted.series_instance_uid, SERIES_UID);
        assert_eq!(converted.frame_count, 2);
        assert_eq!(converted.source_paths, series.source_paths);
        assert!(output.exists());
        assert_eq!(fs::read_dir(output.parent().unwrap()).unwrap().count(), 1);

        let combined = open_file(&output).unwrap();
        assert_eq!(
            get_string(&combined, tags::SOP_CLASS_UID).as_deref(),
            Some(BREAST_TOMOSYNTHESIS_SOP_CLASS_UID)
        );
        assert_eq!(get_string(&combined, tags::MODALITY).as_deref(), Some("MG"));
        assert!(combined.element(tags::VIEW_CODE_SEQUENCE).is_ok());
        assert_eq!(get_i32(&combined, tags::NUMBER_OF_FRAMES), Some(2));
        assert_eq!(get_u16(&combined, tags::ROWS), Some(ROWS));
        assert_eq!(get_u16(&combined, tags::COLUMNS), Some(COLUMNS));

        let shared_groups = combined
            .element(tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE)
            .expect("converted DBT has shared functional groups")
            .items()
            .expect("shared functional groups is a sequence");
        assert_eq!(shared_groups.len(), 1);
        for required_group in [
            tags::PIXEL_MEASURES_SEQUENCE,
            tags::PLANE_ORIENTATION_SEQUENCE,
            tags::FRAME_ANATOMY_SEQUENCE,
            tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE,
            tags::FRAME_VOILUT_SEQUENCE,
        ] {
            assert!(
                shared_groups[0].element(required_group).is_ok(),
                "missing shared functional group {required_group}"
            );
        }

        let per_frame_groups = combined
            .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
            .expect("converted DBT has per-frame functional groups")
            .items()
            .expect("per-frame functional groups is a sequence");
        assert_eq!(per_frame_groups.len(), 2);
        for frame in per_frame_groups {
            for required_group in [
                tags::FRAME_CONTENT_SEQUENCE,
                tags::PLANE_POSITION_SEQUENCE,
                tags::DERIVATION_IMAGE_SEQUENCE,
                tags::X_RAY3_D_FRAME_TYPE_SEQUENCE,
            ] {
                assert!(
                    frame.element(required_group).is_ok(),
                    "missing per-frame functional group {required_group}"
                );
            }
        }

        let pixels = combined
            .element(tags::PIXEL_DATA)
            .unwrap()
            .to_bytes()
            .unwrap();
        assert_eq!(&pixels[..BYTES_PER_FRAME], frame_bytes(1, BYTES_PER_FRAME));
        assert_eq!(&pixels[BYTES_PER_FRAME..], frame_bytes(2, BYTES_PER_FRAME));
    }

    #[test]
    fn write_combined_dbt_series_errors_on_malformed_pixel_data() {
        let temp = tempdir().unwrap();
        let input = temp.path().join("input");
        fs::create_dir_all(input.join("study")).unwrap();

        write_test_slice(
            &input.join("study/instance_1.dcm"),
            SERIES_UID,
            1,
            ROWS,
            frame_bytes(1, BYTES_PER_FRAME),
        );
        write_test_slice(
            &input.join("study/instance_2.dcm"),
            SERIES_UID,
            2,
            ROWS,
            frame_bytes(2, BYTES_PER_FRAME - 2),
        );

        let scan = scan_dbt_study(&input, DbtScanOptions).unwrap();
        let series = scan.conversion_needed_series.first().unwrap();
        let error = write_combined_dbt_series(
            &input,
            series,
            temp.path().join("output").join("combined.dcm"),
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("PixelData length"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn scan_dbt_study_rejects_mixed_geometry_before_series_conversion() {
        let temp = tempdir().unwrap();
        let input = temp.path().join("input");
        fs::create_dir_all(input.join("study")).unwrap();

        write_test_slice(
            &input.join("study/instance_1.dcm"),
            SERIES_UID,
            1,
            ROWS,
            frame_bytes(1, BYTES_PER_FRAME),
        );
        write_test_slice(
            &input.join("study/instance_2.dcm"),
            SERIES_UID,
            2,
            ROWS + 1,
            frame_bytes(2, (ROWS as usize + 1) * COLUMNS as usize * 2),
        );

        let scan = scan_dbt_study(&input, DbtScanOptions).unwrap();

        assert!(scan.conversion_needed_series.is_empty());
        assert_eq!(scan.unsupported_series.len(), 1);
        assert_eq!(
            scan.unsupported_series[0].reason,
            "mixed image dimensions or pixel attributes in DBT series"
        );
    }

    fn write_test_slice(
        path: &Path,
        series_instance_uid: &str,
        instance_number: i32,
        rows: u16,
        pixel_data: Vec<u8>,
    ) {
        let sop_instance_uid = format!("{series_instance_uid}.{instance_number}");
        let mut obj = InMemDicomObject::new_empty();
        put_str(&mut obj, tags::SOP_CLASS_UID, uids::CT_IMAGE_STORAGE);
        put_str(&mut obj, tags::SOP_INSTANCE_UID, &sop_instance_uid);
        put_str(&mut obj, tags::STUDY_INSTANCE_UID, STUDY_UID);
        put_str(&mut obj, tags::SERIES_INSTANCE_UID, series_instance_uid);
        put_str(&mut obj, tags::MODALITY, "CT");
        put_str(&mut obj, tags::IMAGE_LATERALITY, "L");
        put_str(&mut obj, tags::VIEW_POSITION, "MLO");
        put_str(&mut obj, tags::SERIES_DESCRIPTION, "TOMO L MLO");
        obj.put(DataElement::new(
            tags::IMAGE_TYPE,
            VR::CS,
            PrimitiveValue::Strs(
                vec![
                    "DERIVED".to_string(),
                    "PRIMARY".to_string(),
                    "TOMO".to_string(),
                ]
                .into(),
            ),
        ));
        obj.put(DataElement::new(
            tags::INSTANCE_NUMBER,
            VR::IS,
            instance_number.to_string(),
        ));
        obj.put(DataElement::new(
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            PrimitiveValue::Strs(
                vec![
                    "0".to_string(),
                    "0".to_string(),
                    instance_number.to_string(),
                ]
                .into(),
            ),
        ));
        obj.put(DataElement::new(
            tags::IMAGE_ORIENTATION_PATIENT,
            VR::DS,
            PrimitiveValue::Strs(
                vec![
                    "1".to_string(),
                    "0".to_string(),
                    "0".to_string(),
                    "0".to_string(),
                    "1".to_string(),
                    "0".to_string(),
                ]
                .into(),
            ),
        ));
        obj.put(DataElement::new(
            tags::PIXEL_SPACING,
            VR::DS,
            PrimitiveValue::Strs(vec!["0.1".to_string(), "0.1".to_string()].into()),
        ));
        obj.put(DataElement::new(tags::SLICE_THICKNESS, VR::DS, "1"));
        obj.put(DataElement::new(
            tags::FRAME_OF_REFERENCE_UID,
            VR::UI,
            "1.2.826.0.1.3680043.10.100.4",
        ));
        obj.put(DataElement::new(tags::WINDOW_CENTER, VR::DS, "2048"));
        obj.put(DataElement::new(tags::WINDOW_WIDTH, VR::DS, "4096"));
        obj.put(DataElement::new(tags::RESCALE_INTERCEPT, VR::DS, "0"));
        obj.put(DataElement::new(tags::RESCALE_SLOPE, VR::DS, "1"));
        obj.put(DataElement::new(tags::RESCALE_TYPE, VR::LO, "US"));
        obj.put(sequence_element(
            tags::ANATOMIC_REGION_SEQUENCE,
            vec![code_item("76752008", "SCT", "Breast")],
        ));
        obj.put(sequence_element(
            tags::VIEW_CODE_SEQUENCE,
            vec![code_item("399368009", "SCT", "medio-lateral oblique")],
        ));
        put_str(&mut obj, tags::BREAST_IMPLANT_PRESENT, "NO");
        put_str(&mut obj, tags::BURNED_IN_ANNOTATION, "NO");
        put_str(&mut obj, tags::LOSSY_IMAGE_COMPRESSION, "00");
        put_u16(&mut obj, tags::ROWS, rows);
        put_u16(&mut obj, tags::COLUMNS, COLUMNS);
        put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, "MONOCHROME2");
        put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
        put_u16(&mut obj, tags::BITS_STORED, 12);
        put_u16(&mut obj, tags::HIGH_BIT, 11);
        put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
        obj.put(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::from(pixel_data),
        ));

        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
                    .media_storage_sop_instance_uid(sop_instance_uid),
            )
            .unwrap();
        file_obj.write_to_file(path).unwrap();
    }

    fn put_str(obj: &mut InMemDicomObject, tag: Tag, value: &str) {
        obj.put(DataElement::new(tag, VR::CS, PrimitiveValue::from(value)));
    }

    fn put_u16(obj: &mut InMemDicomObject, tag: Tag, value: u16) {
        obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(value)));
    }

    fn frame_bytes(seed: u8, length: usize) -> Vec<u8> {
        vec![seed; length]
    }
}
