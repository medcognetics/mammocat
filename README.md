# Mammocat - DICOM Mammography Metadata Extraction

A Rust library and CLI tool for extracting mammography metadata from DICOM files. Ported from the Python `dicom-utils` library with a focus on performance and type safety.

## Features

- **Mammogram Type Classification**: Automatically determines if a mammogram is TOMO, FFDM, SYNTH, DBT MIP, or SFM
- **DBT Object Classification**: Reports whether DBT is stored as a multi-frame volume or split slice object
- **Laterality Detection**: Extracts breast laterality (Left/Right/Bilateral) with fallback hierarchy
- **View Position Parsing**: Identifies view positions (CC, MLO, ML, etc.) with pattern matching
- **Canonical View Coding**: Parses the complete CID 4014 base-view and CID 4015 modifier sets from current SCT tuples, retired SNOMED scheme aliases, and conservative fallbacks
- **Metadata Completion**: Plans or writes missing canonical mammography fields without replacing populated values
- **Implant Status**: Detects breast implant presence
- **Processing Intent**: Identifies "FOR PROCESSING" images
- **Preferred View Selection**: Automatically selects the best mammogram for each standard view
- **Validation Reports**: Checks whether files or directories are ready for metadata extraction or preferred-view selection
- **Python Bindings**: PyO3 APIs for extraction, selection, planning, validation, and DBT conversion
- **Node/TypeScript Bindings**: Synchronous NAPI-RS package for metadata extraction, orientation assessment, and preferred-view selection
- **Orientation Assessment**: Exact PatientOrientation comparison for conventional RCC, LCC, RMLO, and LMLO display
- **Rust API and CLIs**: Library interfaces and six command-line programs for metadata and collection workflows
- **Static Types**: Rust, Python stubs, and TypeScript declarations for public interfaces
- **Tests**: Rust, Python, and Node coverage for core logic and language bindings

## Installation

### From Source

Mammocat supports Rust 1.88 or newer and pins normal development builds to Rust
1.100.1 through `rust-toolchain.toml`. Python bindings require Python 3.11 or newer.
Node bindings require Node.js 22 or newer.

```bash
git clone <repository-url>
cd mammocat
cargo build --release
```

The binaries will be available at `target/release/mammocat`, `target/release/mammofill`, `target/release/mammoselect`, `target/release/mammoplan`, `target/release/mammovalidate`, and `target/release/dbt-combine`.

Build the local Node/TypeScript package:

```bash
make node-install
make node-build
make node-pack
```

The `node/` package keeps metadata for optional prebuilt binaries on Linux x64 GNU, macOS x64, macOS arm64, and Windows x64 MSVC. Local repository builds omit those unpublished packages.

### Install the Node package from an exact commit

Use the full commit SHA in a consumer `package.json`:

```json
{
  "dependencies": {
    "@medcognetics/mammocat": "git+https://github.com/medcognetics/mammocat.git#<full-commit-sha>"
  }
}
```

Then install without the unpublished optional binary packages:

```bash
npm install --omit=optional
```

npm clones the repository, installs the root build dependency, and runs `prepare`. The build uses `node/`, `core/`, and the Cargo workspace, then packages the host `.node` file with `node/index.js` and `node/index.d.ts`. The consumer needs Git, Node.js 22 or newer, Rust 1.88 or newer, Cargo, and the native toolchain for the host target.

Commit the generated `package-lock.json`. It records the full commit SHA, so a clean install uses the same source revision:

```bash
npm ci --omit=optional
```

## Usage

### Command Line

Extract metadata from a DICOM file:

```bash
# Text output (default)
mammocat path/to/mammogram.dcm

# JSON output (requires 'json' feature)
cargo build --release --features json
mammocat --format json path/to/mammogram.dcm

# Verbose logging
mammocat --verbose path/to/mammogram.dcm
```

`mammocat` reports mammography classification fields plus file-meta transfer syntax details, including `transfer_syntax_uid`, `transfer_syntax_name`, and `compression_type` in JSON output.

### mammofill - Conservative Metadata Completion

Preview or apply missing canonical fields:

```bash
# Preview one file or a recursive directory without writing
mammofill --dry-run /path/to/input
mammofill --dry-run --format json /path/to/input

# Write a file or mirror a directory
mammofill input.dcm output.dcm
mammofill /path/to/input-directory /path/to/output-directory

# Replace files atomically and retain explicit backups
mammofill --in-place --backup-suffix .bak /path/to/input
```

By default, `mammofill` writes only exact or structural, conflict-free results. `--allow-heuristic` also permits conflict-free results inferred from descriptions or paddle text. Populated values are never replaced. It does not infer `PositionerType` from the SOP Class because supported mammography IODs permit both `MAMMOGRAPHIC` and `NONE`. Signed instances are refused unless `--strip-signatures` is supplied. Copy mode refuses existing outputs unless `--force` is supplied.

The CLI supports the two Digital Mammography SOP Classes, Breast Tomosynthesis Image Storage, and the two Breast Projection X-Ray Image Storage SOP Classes. It preserves SOP identity, transfer syntax, permissions, and Pixel Data, then reopens and validates each output before the atomic rename. Each changed instance receives an appended [`OriginalAttributesSequence`](https://dicom.nema.org/medical/dicom/current/output/chtml/part03/sect_C.12.html) audit item. Directory scans do not follow symbolic links.

Exit code `0` means all files completed without issues, `1` means processing completed with a DICOM conflict, refusal, or unsupported SOP Class, and `2` means at least one runtime or I/O error occurred. Reports use stdout; progress and diagnostics use stderr.

### mammoselect - Preferred View Selection

Select the best mammogram for each standard view (L-CC, R-CC, L-MLO, R-MLO) from a directory:

```bash
# Select preferred views from the most complete study
mammoselect /path/to/dicom_directory

# Use tomo-first ordering (TOMO > FFDM > SYNTH > DBT MIP > SFM)
mammoselect --preference tomo-first /path/to/directory

# Error if usable records contain multiple studies or missing StudyInstanceUID
mammoselect --strict /path/to/directory

# Output as JSON
mammoselect --format json /path/to/directory

# Output file paths only (useful for scripting)
mammoselect --format paths /path/to/directory

# Permit ML, but not LM or LMO, as an MLO fallback
mammoselect --allowed-fallback-views ml /path/to/directory

# Permit only implant-displaced and spot-compression modifiers
mammoselect --allowed-view-modifiers implant-displaced,spot-compression /path/to/directory

```

`mammoselect` never mixes studies in its output. After filtering, it groups usable
candidate records by `StudyInstanceUID`, chooses the study with the most true
standard-view slots, then uses MLO-like/CC-like candidate coverage as a
tie-break. If multiple known studies are still tied, the lowest
`StudyInstanceUID` is selected. Records without `StudyInstanceUID` are treated
as singleton fallback groups in default mode and sort after known studies on
equal completeness. When `--require-common-modality` is used, completeness is
scored within the best single modality group for each study. Default mode emits
a warning when usable candidates span multiple study groups so callers know only
the most complete study was selected.

Use `--strict` when a directory must contain exactly one usable study. Strict
mode fails if usable candidates span more than one `StudyInstanceUID` or if any
usable candidate is missing `StudyInstanceUID`.

Candidate ranking first prefers standard CC/MLO base views, then views without CID 4015 modifiers other than Implant Displaced. An otherwise equivalent Implant Displaced view is preferred. Implant Displaced combined with another modifier remains a modified view.

Selection records exclude recognized specimen, interventional, contrast subtraction,
and failed exposures before ranking. The check uses image type, shared and per-frame X-ray 3D frame types, paddle,
view and exposure fields, dedicated equipment, and narrow device-specific rules
(FDR-3000AWS processing codes and gridless GE stereotactic dimensions).
A biopsy history in the series description, low compression force, and diagnostic
spot compression or magnification alone do not trigger this exclusion.

For these acquisitions, `MammogramRecord` constructors return an extraction error
with the reason. Batch selection skips the file. Use `MammogramExtractor` for
metadata and `validate_dicom` for the selection reason. The collection planner
withholds DBT series with an excluded member to prevent incomplete stacks.
It follows series and concatenation identifiers across incomplete headers.
It checks projection and ordering evidence before withholding 2D views that
may be surviving slices. Explicit synthetic views can carry copied volume tags.
For rejected series with many incompatible partial headers, selection limits
the number of geometry combinations and withholds ambiguous DBT candidates.
Standalone DBT conversion remains available.

View admission is configured independently from ranking. `--only-standard-views` rejects all non-standard base views. `--allowed-fallback-views` always retains exact CC/MLO and admits only the listed ML, LM, LMO, XCCL, or XCCM fallbacks. `--only-unmodified-views` requires no recognized CID 4015 modifiers. `--allowed-view-modifiers` admits an unmodified view or a compound view only when every recognized modifier is listed. These filters run before study selection, so a fallback can never be merged from a different study. `--exclude-implants` remains separate because it evaluates breast-implant presence, not the Implant Displaced view modifier.

Text and JSON output include the conventional orientation assessment for each selected
record. `--format paths` remains path-only.

### mammoplan - Mammography Input Planning

Build a collection-level input plan for 2D mammography views and DBT inputs:

```bash
# Plan both 2D mammography views and DBT inputs
mammoplan /path/to/dicom_directory --format json

# Plan only 2D mammography views
mammoplan --include-2d /path/to/directory --format json

# Plan only DBT composition inputs and volume candidates
mammoplan --include-dbt /path/to/directory --format json

# Prefer synthetic 2D views over FFDM when both exist for the same view
mammoplan --prefer-synthetic-2d /path/to/directory --format json
```

If no `--include-*` flags are supplied, `mammoplan` includes both input groups.
When any include flag is supplied, only the requested groups are included. The
JSON report includes `plan`, `views`, `dbt`, `source_objects`, `warnings`,
and `summary`. Unlike `mammoselect`, `mammoplan` searches recursively so a study
root with per-series subdirectories can be planned in one call. Text output
summarizes warnings by default; pass `--verbose` to include per-file warning
details.

Selected views and source diagnostics include conventional orientation assessments.
The summary reports deterministic counts for all four orientation statuses; verbose text
also lists each source status.

### mammovalidate - DICOM Validation

Validate one DICOM file, non-recursive directory, or ZIP archive before running `mammocat` or `mammoselect`:

```bash
# Selection-readiness profile (default)
mammovalidate /path/to/mammogram.dcm
mammovalidate /path/to/dicom_directory
mammovalidate /path/to/dicom_archive.zip

# Looser profile: only require mammocat metadata extraction readiness
mammovalidate --profile extraction /path/to/mammogram.dcm

# JSON report
cargo build --release --features json
mammovalidate --format json /path/to/dicom_archive.zip
```

The selection profile treats missing selection-critical fields as validation failures, including non-`MG` or missing modality, unknown laterality or view, missing key UIDs, invalid dimensions/frames, invalid bit-depth relationships, and missing `PixelData`. It reports likely filtering or ranking issues, such as `FOR PROCESSING`, secondary capture, non-standard views, CID 4015 modifiers, implants, unusual pixel layouts, lossy compression metadata, and optional metadata gaps, as warnings. Conventional orientation findings never invalidate a file: `matches` passes, `requires_flip` and `indeterminate` warn, and `not_applicable` is informational. It also checks fixed values through the same canonical registry used by `mammofill`. Directory and ZIP validation check four-view coverage after applying the same filter options used by `mammoselect`.

Exit code `0` means validation passed, `1` means validation completed and found problems, and `2` means the tool hit a runtime or output error.

Example output:

```
Mammogram Metadata
==================

Type                    : ffdm
DBT Object Kind         : none
Laterality              : left
View Position           : cc
Orientation Status      : matches
Expected Orientation    : A\R
Observed Orientation    : A\R
Image Type              : ORIGINAL|PRIMARY
For Processing          : false
Has Implant             : false

Derived Properties
------------------
Standard View           : true
Is 2D                   : true
```

### As a Library

Add to your `Cargo.toml`:

```toml
[dependencies]
mammocat-core = { path = "core" }
```

Use in your code:

```rust
use mammocat_core::{MammogramExtractor, MammogramType, Laterality, ViewPosition};
use dicom_object::open_file;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Open DICOM file
    let dcm = open_file("mammogram.dcm")?;

    // Extract metadata
    let metadata = MammogramExtractor::extract_file(&dcm)?;

    // Access extracted information
    println!("Type: {}", metadata.mammogram_type.simple_name());
    println!("Laterality: {}", metadata.laterality);
    println!("View: {}", metadata.view_position);
    println!("Pixel spacing: {:?}", metadata.pixel_spacing);
    println!("Transfer syntax: {:?}", metadata.transfer_syntax_uid);
    println!("Compression: {:?}", metadata.compression_type);
    println!("Is standard view: {}", metadata.is_standard_view());

    Ok(())
}
```

Preferred-view filtering uses explicit policies:

```rust
use mammocat_core::{
    FilterConfig, ViewFallbackPolicy, ViewModifierPolicy, ViewPosition,
};
use std::collections::BTreeSet;

let filter = FilterConfig::default()
    .with_view_fallback_policy(ViewFallbackPolicy::AllowList(BTreeSet::from([
        ViewPosition::Ml,
    ])))
    .with_view_modifier_policy(ViewModifierPolicy::UnmodifiedOnly);
```

`AllRecognized` preserves the default behavior. `StandardOnly` rejects every fallback, and `UnmodifiedOnly` rejects every recognized modifier. Within the fallback policy, an `AllowList` always admits exact CC/MLO views. Within the modifier policy, an `AllowList` always admits unmodified records. A record must pass both policies.

Completion is also available as a reusable Rust API:

```rust
use mammocat_core::{apply_completion_plan, plan_completion, CompletionOptions};
use dicom_object::open_file;

let mut dcm = open_file("mammogram.dcm")?;
let plan = plan_completion(&dcm, &CompletionOptions::default());
let report = apply_completion_plan(&mut dcm, &plan)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`plan_completion` never mutates the object. Its plan is bound to the source object's SOP identity and current completion evidence. `apply_completion_plan` rejects a different or subsequently changed object and requires a new plan. Use `complete_file` for temporary-file writes, invariant checks, output validation, and atomic replacement.

### Node/TypeScript API

The `node/` package builds `@medcognetics/mammocat`, a synchronous NAPI-RS API that returns JSON-safe camelCase objects.

```ts
import {
  assessConventionalOrientation,
  extractMetadata,
  selectPreferredViews,
  selectPreferredViewsFromDirectory,
} from "@medcognetics/mammocat"

const metadata = extractMetadata({ path: "study/R_CC.dcm" })
const orientation = assessConventionalOrientation({ path: "study/R_CC.dcm" })
const selection = selectPreferredViewsFromDirectory("study", {
  viewFallbackPolicy: { mode: "allow-list", allowedViews: ["ml"] },
  viewModifierPolicy: {
    mode: "allow-list",
    allowedModifiers: ["implant-displaced", "spot-compression"],
  },
})

const bufferSelection = selectPreferredViews([
  { path: "study/R_CC.dcm" },
  { bytes: new Uint8Array(dicomBytes), filename: "L_CC.dcm" },
])

console.log(metadata.pixelSpacing?.column)
console.log(metadata.viewModifiers)
console.log(metadata.conventionalOrientation.status)
console.log(orientation.horizontalFlipRequired)
console.log(selection.views.rcc?.source)
console.log(bufferSelection.inputErrors)
```

`PreferredViewSelection.views` always uses the fixed keys `rcc`, `lcc`, `rmlo`, and `lmlo`; missing slots are `null`. Bulk selection reports unreadable or unsupported DICOM inputs in `inputErrors`, while invalid API argument shapes throw. Omitted view policies allow all recognized fallbacks and modifiers. The default type policy targets annotator-focused 2D inputs, excluding TOMO and DBT objects unless an explicit `preferenceOrder` override is supplied.

The publish-oriented package metadata under `node/` supports prebuilt native packages for Linux x64 GNU, macOS x64, macOS arm64, and Windows x64 MSVC. A commit-pinned Git install instead builds the matching native binary from source and stores it inside the installed package.

Python exposes the same policy model through factory methods:

```python
from mammocat import FilterConfig, ViewFallbackPolicy, ViewModifierPolicy, ViewPosition

filter_config = FilterConfig(
    view_fallback_policy=ViewFallbackPolicy.allow_list([ViewPosition.ML]),
    view_modifier_policy=ViewModifierPolicy.unmodified_only(),
)
```

### Python Planning, Validation, and Orientation API

The validation bindings return the same dictionary schema as `mammovalidate --format json`.

```python
from pathlib import Path

from mammocat import (
    assess_conventional_orientation,
    plan_mammography_collection,
    validate_dicom,
    validate_directory,
)

file_report = validate_dicom("mammogram.dcm")
directory_report = validate_directory(Path("dicoms.zip"), profile="selection")
input_plan = plan_mammography_collection(
    Path("dicoms"),
    include_2d=True,
    include_dbt=True,
    prefer_synthetic_2d=False,
)
orientation = assess_conventional_orientation("mammogram.dcm")

if not file_report["summary"]["valid"]:
    print(file_report["files"][0]["errors"])
```

### Conventional Mammography Orientation

`assess_conventional_orientation` compares the two PatientOrientation components with
the conventional orientation for unilateral standard views:

| View | Expected PatientOrientation |
| --- | --- |
| RCC | `P\L` |
| LCC | `A\R` |
| RMLO | `P\FL` |
| LMLO | `A\FR` |

Each observed component must exactly match its expected value or its complete anatomical
inverse using `A`/`P`, `R`/`L`, and `F`/`H`. The result is `matches`, `requires_flip`,
`indeterminate`, or `not_applicable`, with nullable horizontal and vertical flip flags.
Missing, empty, malformed, partial, reordered, lowercase, unsupported, or conflicting
evidence is never treated as a safe flip. Non-standard views and unsupported laterality
are `not_applicable`. The standalone Rust, Python, and Node functions parse any readable
DICOM object without modality, SOP Class, or mammogram-type gating.

The component order follows the DICOM definition: the first value describes the positive
row axis from left to right, and the second describes the positive column axis from top to
bottom. See [DICOM PS3.3 C.7.6.1.1.1](https://dicom.nema.org/medical/dicom/current/output/chtml/part03/sect_C.7.6.html).
The conventional values are also documented by the
[GE Senographe Pristina DICOM conformance statement](https://www.gehealthcare.com/-/jssmedia/documents/us-global/products/interoperability/dicom/workstation/gehc_dicom-conformance_senoiris-isp4_doc1577748-rev12.pdf?hash=6AA449648E3A553828DCDAF4058947C0&rev=-1).

This API reports metadata only. It does not flip pixels or update spatial, annotation, or
other derived attributes that may become stale after a downstream pixel transformation.

## Classification Algorithms

### Mammogram Type

Mammograms are classified into types:

- **TOMO**: Tomosynthesis/DBT imaging - detected by `NumberOfFrames > 1`, exact `ImageType` component `TOMO`, or collection refinement of ambiguous split-slice DBT series
- **FFDM**: Full Field Digital Mammography - default for "ORIGINAL" images
- **SYNTH**: Synthetic 2D from tomosynthesis - detected by series description, exact `ImageType` component `TOMO_2D`, or `GENERATED_2D` flag
- **DBT MIP**: Single-frame maximum intensity projection derived from a DBT volume. Current recognition covers legacy `LAPLACIAN_MIP` ImageType metadata and the structured Laplacian producer contract using derivation codes and a DBT source reference
- **SFM**: Screen Film Mammography - manually flagged

`DbtObjectKind` separately reports whether TOMO objects are multi-frame `volume`, single-frame `slice`, or `unknown`. DBT MIPs and other non-DBT storage objects report `none`. Single-file extraction treats Fuji-like `DERIVED\PRIMARY` objects with `VolumetricProperties=VOLUME`, allowed/absent `VolumeBasedCalculationTechnique`, concatenation/source-volume tags, and supporting tomosynthesis evidence as `unknown` because some vendors copy those fields onto singleton synthetic 2D objects. Directory selection and validation refine only large same-series ambiguous groups to `Tomo`/`slice`; ambiguous singleton objects stay `unknown` even when they pair with a split-slice series. Tomosynthesis acquisition tags like `TomoClass`, source-image count, or processing text are supporting evidence only; tomo angle is not used as a classifier by itself.
DBT MIP recognition uses DICOM metadata only. Filenames are not classification evidence. The type is an eligible 2D fallback ranked after FFDM and SYNTH.
`ImageType` component matching is exact: `TOMO_PROJ` is not treated as `TOMO`.

### Laterality

Laterality is extracted using a fallback hierarchy:

1. `ImageLaterality` tag
2. `Laterality` tag
3. `FrameLaterality` in `SharedFunctionalGroupsSequence`

Values are parsed as: `"L"` → Left, `"R"` → Right, `"B"` → Bilateral. The observed legacy value `"BILATERAL"` is accepted for reading but is not rewritten when populated.

### View Position

View metadata is resolved by the shared canonical parser from:

- current `(CodingSchemeDesignator, CodeValue)` tuples
- documented SNOMED-RT identifiers under the retired `SRT`, `SNM3`, and `99SDM` scheme designators, including the deprecated XCC codes that DICOM requires receivers to recognize
- exact normalized `CodeMeaning` when a tuple is incomplete
- `ViewPosition`, paddle text, and descriptions as heuristic evidence

[CID 4014](https://dicom.nema.org/medical/dicom/current/output/chtml/part16/sect_cid_4014.html) base views are ML, MLO, LM, LMO, CC, FB, SIO, ISO, XCCL, XCCM, and breast specimen. [CID 4015](https://dicom.nema.org/medical/dicom/current/output/chtml/part16/sect_CID_4015.html) modifiers are parsed from the standard nested `ViewModifierCodeSequence` and tolerated at the non-standard top level. Coded base views are authoritative; disagreements remain visible as diagnostics. `AT` and `CV` are modifiers, not base views.

Version 0.2.0 removes `ViewPosition::At` and `ViewPosition::Cv` from Rust, Python, and Node metadata. Use `MammographyViewModifier::AxillaryTail` and `MammographyViewModifier::Cleavage`.

Version 0.3.0 replaces `FilterConfig.exclude_non_standard_views` with `ViewFallbackPolicy` and adds `ViewModifierPolicy`. Migrate `exclude_non_standard_views=true` to `ViewFallbackPolicy::StandardOnly` in Rust or `ViewFallbackPolicy.standard_only()` in Python. The removed JSON field is rejected so an old restrictive configuration cannot silently become permissive.

## Architecture

```
mammocat/
├── Cargo.toml                      # Rust workspace manifest
├── Makefile                        # Build, test, and quality commands
├── core/                           # Rust library, CLIs, and Python bindings
│   ├── Cargo.toml
│   ├── benches/
│   │   └── mammoplan.rs            # Criterion planning benchmarks
│   ├── src/
│   │   ├── types/                  # Core type system
│   │   │   ├── enums.rs            # Domain enums, including CID 4014/4015 types
│   │   │   ├── filter.rs           # Selection filters
│   │   │   ├── image_type.rs       # ImageType struct
│   │   │   ├── pixel_spacing.rs
│   │   │   └── view.rs             # MammogramView
│   │   ├── extraction/             # Classification algorithms
│   │   │   ├── tags.rs             # DICOM tag constants and helpers
│   │   │   ├── mammo_type.rs       # Type classification
│   │   │   ├── laterality.rs       # Laterality extraction
│   │   │   ├── orientation.rs      # Conventional PatientOrientation assessment
│   │   │   ├── view_position.rs    # View parsing
│   │   │   └── view_modifiers.rs   # Shared descriptor convenience readers
│   │   ├── selection/              # Preferred view selection
│   │   │   ├── record.rs           # MammogramRecord with comparison
│   │   │   └── views.rs            # get_preferred_views functions
│   │   ├── python/                 # PyO3 bindings
│   │   │   ├── dbt.rs              # DBT scan and conversion bindings
│   │   │   ├── enums.rs            # Python enum wrappers
│   │   │   ├── errors.rs            # Python exception mapping
│   │   │   ├── extractor.rs        # File and byte extraction bindings
│   │   │   ├── filter.rs           # Python selection filters
│   │   │   ├── macros.rs            # Binding conversion helpers
│   │   │   ├── metadata.rs         # PyMammogramMetadata
│   │   │   ├── orientation.rs      # Python orientation assessment
│   │   │   ├── planning.rs         # Collection planning binding
│   │   │   ├── record.rs           # PyMammogramRecord
│   │   │   ├── selection.rs        # Preferred-view selection bindings
│   │   │   ├── utils.rs             # Shared Python conversion utilities
│   │   │   └── validation.rs       # Validation bindings
│   │   ├── api.rs                  # Public API
│   │   ├── dbt.rs                  # DBT scan and conversion
│   │   ├── dicom_files.rs          # Shared DICOM discovery
│   │   ├── planning.rs             # Collection-level input planning
│   │   ├── validation.rs           # File, directory, and ZIP validation
│   │   ├── registry.rs             # Canonical paths, values, aliases, writers, and consumers
│   │   ├── completion.rs           # Completion planning, audit, and safe file writes
│   │   ├── cli/                    # Command-line interface
│   │   │   ├── mod.rs
│   │   │   └── report.rs           # Text formatting
│   │   ├── error.rs                # Error types
│   │   ├── main.rs                 # mammocat CLI entry point
│   │   └── bin/
│   │       ├── dbt-combine.rs      # DBT conversion CLI entry point
│   │       ├── mammofill.rs         # metadata completion CLI entry point
│   │       ├── mammoselect.rs      # mammoselect CLI entry point
│   │       ├── mammoplan.rs        # input planning CLI entry point
│   │       └── mammovalidate.rs    # validation CLI entry point
│   └── tests/
│       ├── dbt.rs                  # Rust DBT integration test
│       └── mammofill.rs            # Rust completion CLI integration test
├── node/                           # NAPI-RS Node/TypeScript package
│   ├── src/lib.rs                  # Synchronous addon API
│   ├── test/                       # Synthetic fixture and API tests
│   ├── npm/                        # Platform package manifests
│   ├── index.js                    # Generated native addon loader
│   ├── index.d.ts                  # Generated TypeScript declarations
│   └── package.json
└── tests/                          # Python API and CLI integration tests
```

## Type System

### Enums

- **`MammogramType`**: Unknown, Tomo, Ffdm, Synth, DbtMip, Sfm
  - Implements preference ordering for deduplication
  - `is_preferred_to()` method for comparison
  - Machine-readable values are `unknown`, `tomo`, `ffdm`, `synth`, `dbt-mip`, and `sfm`
  - Human-readable display uses `s-view` for `Synth`; serialized output uses `synth`

- **`DbtObjectKind`**: None, Volume, Slice, Unknown
  - Describes DBT storage representation independently from `MammogramType`

- **`Laterality`**: Unknown, None, Left, Right, Bilateral
  - `reduce()` method for combining lateralities
  - `opposite()` for getting contralateral side

- **`ViewPosition`**: Unknown, Ml, Mlo, Lm, Lmo, Cc, Fb, Sio, Iso, Xccl, Xccm, Specimen
  - `is_standard_view()`, `is_mlo_like()`, `is_cc_like()` properties

- **`MammographyViewModifier`**: Complete CID 4015 modifier set
  - Drives modifier-aware selection and the derived spot, magnification, and Implant Displaced properties

### Data Structures

- **`ImageType`**: Decomposed DICOM ImageType field (pixels, exam, flavor, extras)
- **`PixelSpacing`**: Pixel spacing in mm with exact two-value parsing and DICOM numeric constraints
  - Values must be finite and positive, with zero allowed only for a matching single-pixel dimension
  - Extraction falls back to valid `ImagerPixelSpacing` when `PixelSpacing` is absent or malformed
- **`MammogramView`**: Combination of laterality + view position
- **`MammogramMetadata`**: Complete extracted metadata
- **`ConventionalOrientationAssessment`**: Expected and observed components plus exact axis-flip requirements

## Dependencies

- **dicom-rs** (0.10): DICOM reading and parsing. Public Rust APIs that accept or return
  dicom-rs values require matching 0.10 types in downstream crates.
- **clap** (4.5): Command-line argument parsing
- **thiserror** (1.0): Error handling
- **regex** (1.10): Pattern matching
- **serde/serde_json** (1.0): Report serialization. These dependencies are always built;
  the `json` feature enables serialization for feature-gated metadata and selection types.
- **zip** (9.7.3): ZIP archive validation. The Rust error variant
  `ValidationRuntimeError::ReadZip` now contains a zip 9 error.
  Validation rejects invalid names marked as UTF-8 and duplicate entry names
  after the ZIP reader applies Unicode path overrides. These checks include
  non-DICOM entries. DICOM entries must also have distinct decoded report paths.
- **uuid** (1.26.1): DICOM UID generation during DBT conversion
- **pyo3** (0.29.3, optional): Python bindings enabled by the `python` feature
- **napi/napi-derive** (3.17.0/3.8.0, Node package): NAPI-RS bindings
- **chrono**: UTC audit timestamps
- **indicatif**: stderr progress reporting for `mammofill`

## Testing

Run all tests (Rust + Python):

```bash
make test
```

Run Python tests only:

```bash
make test-python
```

Run Rust tests only:

```bash
make test-rust
```

Run Python tests with coverage:

```bash
make test-cov
```

Run specific Rust test:

```bash
cargo test test_name
```

Run Node package checks:

```bash
make node-install
make node-build
make node-test
make node-test-git-install
make node-typecheck
make node-pack
```

Python 3.14 builds are supported directly through PyO3 0.29.

Current test coverage includes Rust unit/integration tests and Python tests covering:
- Enum behavior and ordering
- String parsing and pattern matching
- Classification algorithm logic
- Data structure operations
- Preferred view selection
- Python bindings API (via pytest)
- Node/TypeScript bindings API, JSON round trips, file/buffer parity, directory selection, and commit-pinned Git installation

## Continuous Integration

GitHub Actions uses five workflows:

- `CI` runs Python 3.11 and the full Python 3.14/Rust/Node gate on pull requests to
  `master`, pushes to `master`, and manual dispatches on GitHub-hosted `ubuntu-24.04`
  runners without dependency caches.
- `Production Build` verifies release Rust binaries, a wheel installed into an isolated
  Python 3.14 environment, and the Node package nightly at 04:17 UTC.
- `Slow Linux` checks Rust 1.88, Python coverage, and commit-pinned npm Git installation
  nightly at 05:17 UTC.
- `Native Platforms` checks all four declared N-API targets each Saturday at 06:17 UTC.
- `Dependency Health` runs security and deprecation reports each Monday at 03:17 UTC.
  Vulnerabilities fail the security job. RustSec maintenance notices, including unmaintained,
  yanked, and unsound packages, remain visible in the informational deprecation report.
  Incomplete or unparsable reports fail either job. Each job writes its report, including
  finding identifiers, to the job summary.

Workflows do not upload artifacts. The Python coverage summary appears in the `Slow Linux`
job log. For full reports, run `make test-cov`, `make security-audit`, or
`make deprecation-report` locally.

The security job intentionally has no advisory exceptions. The GitHub Actions pull-request gate
jobs are `CI / linux-python-min` and `CI / linux-full`. Verify both trusted and fork pull-request
paths before making those checks required in branch protection.

## Future Enhancements

- [ ] Add metadata fields required by downstream consumers.
- [ ] Evaluate parallel collection processing with repository benchmarks before adding a concurrency dependency.

## Python Compatibility

This implementation targets behavioral compatibility with the Python `dicom-utils`
algorithms listed below. The repository does not contain a Python-versus-Rust benchmark,
so it does not claim a cross-language speedup.

The Criterion benchmark at `core/benches/mammoplan.rs` measures Rust collection-planning workloads:

```bash
cargo bench -p mammocat-core --bench mammoplan
```

Reference Python files:
- `dicom-utils/dicom_utils/types.py` - Core algorithms
- `dicom-utils/dicom_utils/container/record.py` - Metadata extraction patterns

## License

This project is licensed under the Apache License 2.0 - see the [LICENSE.md](LICENSE.md) file for details.

## Contributing

Before submitting a change:

1. All tests pass (`make test`)
2. Code is formatted (`make format`)
3. All quality checks pass (`make quality`)
4. Add tests for new features

### Development Workflow

```bash
# Install dependencies
make dev

# Build the project
make build

# Run all tests
make test

# Check and fix code quality
make quality-fix

# Run everything (install, build, test, check quality)
make all
```
