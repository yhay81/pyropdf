//! The PyO3 binding, the only crate that depends on PyO3 (DESIGN.md section
//! 11). It builds the extension module `pyropdf._core`.

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests grow standard collections freely; F6 binds the binding's own code"
    )
)]

use pyo3::prelude::*;

mod annotations;
mod buffers;
mod cancel;
mod catalog_index;
mod changes;
mod check;
mod content;
mod content_walk;
mod document;
mod errors;
mod fax;
mod fonts;
mod forms;
mod history;
mod images;
mod items;
mod layout;
mod objects;
mod ocr;
mod outline;
mod page_labels;
mod pages;
mod pixmap;
mod render;
mod revisions;
mod schema;
mod security;
mod shadings;
mod sign;
mod source;
mod text;
mod tree;
mod unrotate;
#[cfg(windows)]
mod windows_permissions;

/// The extension module of pyropdf, which `python/pyropdf` imports.
///
/// It runs without the GIL on free-threaded CPython: a document's state is
/// behind its own locks, and reads work on immutable versions (DESIGN.md
/// section 4.6; tests/test_threads.py).
#[pymodule(gil_used = false)]
mod _core {
    #[pymodule_export]
    use super::annotations::links::{
        link_add, link_edit, link_list, link_read, named_destinations,
    };
    #[pymodule_export]
    use super::annotations::{
        _stale_appearances, annotation_add, annotation_attach, annotation_draw_face,
        annotation_edit, annotation_face, annotation_geometry, annotation_list, annotation_open,
        annotation_pixmap, annotation_popup, annotation_read, annotation_remove, annotation_reply,
        annotation_text,
    };
    #[pymodule_export]
    use super::buffers::{CharColumns, Column, PathColumns};
    #[pymodule_export]
    use super::cancel::CancellationToken;
    #[pymodule_export]
    use super::catalog_index::{_CatalogIndex, catalog_index, catalog_index_computations};
    #[pymodule_export]
    use super::changes::changes;
    #[pymodule_export]
    use super::check::{archival_colour, icc_problem, structural_check, xmp_profiles};
    #[pymodule_export]
    use super::content::{
        _ParsedOperations, decode_inline_image, page_operations, parse_operations,
        serialize_operations,
    };
    #[pymodule_export]
    use super::content_walk::{
        clean_document, clean_page, page_uses_transparency, sanitize_document,
    };
    #[pymodule_export]
    use super::document::{
        _Document, document_header_version, page_result_counts, preflight_counts, probe, web_limits,
    };
    #[pymodule_export]
    use super::errors::{
        DocumentClosedError, EncryptedDocumentError, InternalError, LayoutError, LimitError,
        MalformedPdfError, OcrError, PasswordError, PdfError, StaleObjectError,
    };
    #[pymodule_export]
    use super::fax::{encode_ccitt_g4, encode_image_samples};
    #[pymodule_export]
    use super::fonts::{
        _Font, _FontFile, font_subset_candidates, layout_rich_text, layout_text_fallback,
        mark_font_subset, parse_tounicode, set_fallback_faces, shape_text_fallback, simple_inspect,
        subset_font_program, type0_decode, type0_encode, type0_inspect, type3_codes, type3_draw,
        type3_inspect, used_glyphs,
    };
    #[pymodule_export]
    use super::forms::{
        flatten, form_field, form_field_choices, form_field_details, form_field_draw_face,
        form_field_edit, form_field_fill, form_field_read, form_field_remove, form_field_widgets,
        form_fields, form_repair_radio_groups, form_set_need_appearances, form_walk_counts,
        widget_add, widget_edit, widget_list, widget_read, widget_remove, widget_style,
    };
    #[pymodule_export]
    use super::history::testing::{_test_arm_panic_settler, _test_mark_for_panic, _test_panic};
    #[pymodule_export]
    use super::history::{
        OperationBudget, abort_canvas, begin_canvas, begin_operation, begin_transaction,
        end_transaction, history_clear, history_redo, history_restore, history_save, history_state,
        history_undo, read_operation, set_history_limit,
    };
    #[pymodule_export]
    use super::images::{
        decode_png, encode_jpeg_samples, encoded_image_size, image_placement, image_samples,
        image_stored, jp2_exif, jpeg_frame, jpx_size, nearest_image_samples, pack_image_samples,
        page_image, thumbnail_image, unmatte_image_samples, unpack_image_samples,
    };
    #[pymodule_export]
    use super::items::{cluster_path_boxes, page_content, page_paths};
    #[pymodule_export]
    use super::layout::_LayoutEngine;
    #[pymodule_export]
    use super::objects::{
        attachment_reader, decode_text_string, object_add, object_add_stream, object_contains_key,
        object_delete, object_entry_identity, object_free_nominated, object_free_unreferenced,
        object_get, object_insert, object_keys, object_len, object_lookup, object_numbers,
        object_reference_xobjects, object_replace, object_set, schema_change, schema_created,
        schema_entry, schema_leaf, stream_read, stream_write,
    };
    #[pymodule_export]
    use super::ocr::{
        _HybridText, _OcrEngine, filter_hybrid_ocr_words, hybrid_ocr_page, insert_ocr_layer,
    };
    #[pymodule_export]
    use super::outline::{
        outline_children, outline_entries, outline_item, outline_set_open, outline_set_style,
        outline_set_target, outline_set_title, outline_walk_counts, outline_write,
    };
    #[pymodule_export]
    use super::page_labels::{
        page_label_at, page_label_intervals, page_label_ranges, page_label_walk_count,
    };
    #[pymodule_export]
    use super::pages::{
        CanvasSourceSnapshot, PageForms, PageSnapshot, canvas_copy_image, canvas_page_form,
        canvas_source_page, copy_page_resources, import_pages, import_pages_with_source, new_page,
        page_boxes, page_count, page_geometry, page_index, page_object, page_objects, page_space,
        set_page_box, set_page_rotation, set_pages, snapshot_pages,
    };
    #[pymodule_export]
    use super::pixmap::{
        DeviceCurve, Pixmap, device_curve, inline_color_codes, pixmap_png, recolor_inline_image,
        recolor_samples, render_page, render_pages,
    };
    #[pymodule_export]
    use super::render::render_page_svg;
    #[pymodule_export]
    use super::revisions::{document_revisions, open_revision};
    #[pymodule_export]
    use super::schema::{schema_names, schema_object};
    #[pymodule_export]
    use super::security::{decrypt_legacy_cms, security_state, unlock, verify_integrity};
    #[pymodule_export]
    use super::shadings::{CanvasShadings, canvas_gradient, canvas_gradient_pattern};
    #[pymodule_export]
    use super::sign::{
        _SignatureFile, _SignedRanges, _Signer, begin_signing, certificate_read, document_file,
        rfc3161_tst_info, sign_document, signature_read, timestamp_document, verify_ecdsa,
    };
    #[pymodule_export]
    use super::text::{
        document_text, page_chars, page_layout, page_search, page_selection, page_tables,
        page_text, page_words,
    };
    #[pymodule_export]
    use super::tree::{
        catalog_name_tree_insert, catalog_name_tree_remove, embedded_files_insert,
        embedded_files_remove, name_tree_entries, name_tree_get, name_tree_insert, name_tree_keys,
        name_tree_len, name_tree_remove, name_tree_validate, number_tree_entries, number_tree_get,
        number_tree_insert, number_tree_keys, number_tree_len, number_tree_remove,
        number_tree_validate, page_labels_write, parent_tree_append,
    };
    #[pymodule_export]
    use super::unrotate::remove_page_rotation;

    #[cfg(windows)]
    #[pymodule_export]
    use super::windows_permissions::_copy_windows_dacl;

    /// The version of pyropdf: the version of its crates.
    #[pymodule_export]
    #[expect(non_upper_case_globals)]
    const __version__: &str = env!("CARGO_PKG_VERSION");
}
