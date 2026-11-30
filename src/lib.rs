// Copyright (c) yarutsk authors. Licensed under MIT — see LICENSE.

//! `PyO3` module entry point for the `yarutsk` Rust extension.
//!
//! Layout:
//! - `core` — pure-Rust pipeline (vendored scanner/parser → builder → `YamlNode` → emitter).
//! - `py`   — `PyO3` adapters: `PyYamlMapping`/`PyYamlSequence`/`PyYamlScalar`,
//!   `Schema`, streaming I/O, and the Python ↔ `YamlNode` bridge in `py::convert`.
//!
//! This file wires the two halves: it declares the exception hierarchy
//! (`YarutskError` → `ParseError` / `LoaderError` / `DumperError`), exposes the
//! Python-facing `load*`/`dump*`/`iter_load_all*` entry points, and dispatches
//! each call through `parse_text`/`parse_stream` (load) or `extract_yaml_node`
//! plus `emit_docs(_to)` (dump). The `doc_field!` macro at the bottom of this
//! file generates the per-doc metadata getters/setters reused by all three pyclasses.

#[doc(hidden)]
pub mod core;
mod py;

use std::sync::{Arc, Mutex};

use core::builder::{self, DocMetadata};
use core::emitter::{emit_doc_to, emit_docs, emit_docs_to, is_empty_block_scalar};
use core::types::{YamlNode, drop_yaml_node_iterative};
use py::convert::{
    extract_yaml_node, node_to_doc, parse_stream, parse_stream_first, parse_text, parse_text_first,
};
use py::py_iter::{PyYamlIter, YamlIterInner};
use py::py_mapping::PyYamlMapping;
use py::py_node::PyYamlNode;
use py::py_scalar::PyYamlScalar;
use py::py_sequence::PyYamlSequence;
use py::schema::{Schema, freeze_schema};
use py::streaming::PyStreamWriter;
use py::streaming::{CharsSource, PyIoCharsIter, StringCharsIter};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyList};

pyo3::create_exception!(yarutsk, YarutskError, pyo3::exceptions::PyException);
pyo3::create_exception!(yarutsk, ParseError, YarutskError);
pyo3::create_exception!(yarutsk, LoaderError, YarutskError);
pyo3::create_exception!(yarutsk, DumperError, YarutskError);

/// Take the metadata for document index `i` from a parser output slice;
/// `default()` if `i` is out of range.
fn doc_meta(meta: &[DocMetadata], i: usize) -> DocMetadata {
    meta.get(i).cloned().unwrap_or_default()
}

/// Probe a Python doc object for its doc-level metadata, falling back to
/// defaults if it isn't a `PyYamlNode` subclass instance.
fn doc_meta_from_py(doc: &Bound<'_, PyAny>) -> DocMetadata {
    if let Ok(node) = doc.cast::<PyYamlNode>() {
        return node.borrow().doc_metadata().clone();
    }
    DocMetadata::default()
}

/// Extract a `YamlNode` plus its per-doc metadata from a Python doc object.
fn extract_doc_and_meta(
    doc: &Bound<'_, PyAny>,
    schema: Option<&Bound<'_, Schema>>,
) -> PyResult<(YamlNode, DocMetadata)> {
    let node = extract_yaml_node(doc, schema)?;
    Ok((node, doc_meta_from_py(doc)))
}

/// Accept either `str` or `bytes`/`bytearray`; returns an owned `String`.
/// Bytes input must be UTF-8 — invalid sequences raise `UnicodeDecodeError`.
fn coerce_text(obj: &Bound<'_, PyAny>) -> PyResult<String> {
    if let Ok(s) = obj.extract::<String>() {
        return Ok(s);
    }
    if let Ok(b) = obj.extract::<Vec<u8>>() {
        let py = obj.py();
        return match String::from_utf8(b) {
            Ok(s) => Ok(s),
            Err(e) => {
                let bytes = e.as_bytes().to_vec();
                let utf8_err = e.utf8_error();
                match pyo3::exceptions::PyUnicodeDecodeError::new_utf8(py, &bytes, utf8_err) {
                    Ok(err) => Err(PyErr::from_value(err.into_any())),
                    Err(pyerr) => Err(pyerr),
                }
            }
        };
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "expected str, bytes, or bytearray",
    ))
}

struct Indent(usize);

impl FromPyObject<'_, '_> for Indent {
    type Error = PyErr;

    fn extract(obj: Borrowed<'_, '_, PyAny>) -> Result<Self, Self::Error> {
        let invalid = || {
            pyo3::exceptions::PyValueError::new_err("indent must be an integer from 1 through 128")
        };
        if obj.cast::<PyBool>().is_ok() {
            return Err(invalid());
        }
        let value = obj.extract::<i128>().map_err(|_| invalid())?;
        let value = usize::try_from(value).map_err(|_| invalid())?;
        if !(1..=128).contains(&value) {
            return Err(invalid());
        }
        Ok(Indent(value))
    }
}

/// Source for `do_load` — either a Python stream-like object or owned text.
enum LoadSource<'py> {
    Stream(Bound<'py, PyAny>),
    Text(String),
}

/// Parse + convert one or all docs. Single place that binds the schema borrow,
/// dispatches the parser, and runs the Rust→Python conversion.
#[allow(clippy::needless_pass_by_value)] // matches caller signatures (PyO3 Option<Py<T>>)
fn do_load(
    py: Python<'_>,
    src: LoadSource<'_>,
    schema: Option<Py<Schema>>,
    all: bool,
) -> PyResult<Py<PyAny>> {
    freeze_schema(py, schema.as_ref());
    let sb = schema.as_ref().map(|s| s.bind(py));
    let sb_borrow = sb.map(|s| s.borrow());
    let out = match (src, all) {
        (LoadSource::Stream(s), true) => parse_stream(&s, sb_borrow.as_deref())?,
        (LoadSource::Text(t), true) => parse_text(&t, sb_borrow.as_deref())?,
        (LoadSource::Stream(s), false) => parse_stream_first(&s, sb_borrow.as_deref())?,
        (LoadSource::Text(t), false) => parse_text_first(&t, sb_borrow.as_deref())?,
    };
    if out.docs.is_empty() && !all {
        return Ok(py.None());
    }
    if all {
        let builder::ParseOutput { docs, docs_meta } = out;
        let pydocs: Vec<Py<PyAny>> = docs
            .into_iter()
            .enumerate()
            .map(|(i, d)| node_to_doc(py, d, doc_meta(&docs_meta, i), sb))
            .collect::<PyResult<_>>()?;
        Ok(PyList::new(py, pydocs)?.into_any().unbind())
    } else {
        let mut out = out;
        let meta = doc_meta(&out.docs_meta, 0);
        node_to_doc(py, out.docs.swap_remove(0), meta, sb)
    }
}

/// Build a streaming iterator from a `CharsSource` and schema.
fn make_iter(
    py: Python<'_>,
    src: CharsSource,
    schema: Option<Py<Schema>>,
    error_slot: Option<Arc<Mutex<Option<PyErr>>>>,
) -> PyResult<Py<PyYamlIter>> {
    use core::builder::Builder;
    use core::parser::Parser;

    freeze_schema(py, schema.as_ref());
    let sb = schema.as_ref().map(|s| s.bind(py));
    let sb_borrow = sb.map(|s| s.borrow());
    let policy = sb_borrow.as_deref().and_then(Schema::tag_policy);
    let inner = YamlIterInner {
        parser: Parser::new(src),
        builder: Builder::new(),
        policy,
        done: false,
        error_slot,
    };
    Py::new(py, PyYamlIter::new(inner, schema))
}

/// Sink for `do_dump_all` — stream out doc-by-doc, or accumulate into a string.
enum EmitSink<'py> {
    Stream(Bound<'py, PyAny>),
    String,
}

/// Emit a single doc to either sink. Returns `Some(string)` for `EmitSink::String`,
/// `None` for stream emission.
fn do_dump(
    doc: &Bound<'_, PyAny>,
    sink: EmitSink<'_>,
    schema: Option<&Bound<'_, Schema>>,
    indent: usize,
) -> PyResult<Option<String>> {
    let (node, meta) = extract_doc_and_meta(doc, schema)?;
    match sink {
        EmitSink::String => {
            let output = emit_docs(std::slice::from_ref(&node), &[meta], indent);
            drop_yaml_node_iterative(node);
            Ok(Some(output))
        }
        EmitSink::Stream(stream) => {
            let mut writer = PyStreamWriter::new(stream.unbind());
            let _ = emit_docs_to(std::slice::from_ref(&node), &[meta], indent, &mut writer);
            let result = writer.finish();
            drop_yaml_node_iterative(node);
            result?;
            Ok(None)
        }
    }
}

/// Emit a sequence of docs to either sink. For `Stream`, emits doc-by-doc and
/// synthesises `---` separators. For `String`, batches via `emit_docs`.
fn do_dump_all(
    docs: &Bound<'_, PyAny>,
    sink: EmitSink<'_>,
    schema: Option<&Bound<'_, Schema>>,
    indent: usize,
) -> PyResult<Option<String>> {
    let mut items = docs.try_iter()?;
    let Some(first) = items.next().transpose()? else {
        return Ok(match sink {
            EmitSink::String => Some(String::new()),
            EmitSink::Stream(_) => None,
        });
    };
    let second = items.next().transpose()?;
    let multiple = second.is_some();
    // Only the first document's successor is known here. Later documents are
    // emitted as pulled, as if followed; the one emission shape that depends on
    // it — an empty block scalar at the document root — instead waits for its
    // successor before it is written.
    match sink {
        EmitSink::String => {
            let mut out = String::with_capacity(256);
            let (node, mut meta) = extract_doc_and_meta(&first, schema)?;
            meta.explicit_start |= multiple;
            emit_doc_to(&node, &meta, indent, &mut out, multiple)
                .expect("writing to String is infallible");
            drop_yaml_node_iterative(node);

            let mut pending = second;
            loop {
                let item = match pending.take() {
                    Some(item) => item,
                    None => match items.next().transpose()? {
                        Some(item) => item,
                        None => break,
                    },
                };
                let (node, mut meta) = extract_doc_and_meta(&item, schema)?;
                meta.explicit_start = true;
                let followed = if is_empty_block_scalar(&node) {
                    pending = items.next().transpose()?;
                    pending.is_some()
                } else {
                    true
                };
                emit_doc_to(&node, &meta, indent, &mut out, followed)
                    .expect("writing to String is infallible");
                drop_yaml_node_iterative(node);
            }
            Ok(Some(out))
        }
        EmitSink::Stream(stream) => {
            let mut writer = PyStreamWriter::new(stream.unbind());

            let (node, mut meta) = extract_doc_and_meta(&first, schema)?;
            meta.explicit_start |= multiple;
            let _ = emit_doc_to(&node, &meta, indent, &mut writer, multiple);
            let result = writer.finish();
            drop_yaml_node_iterative(node);
            result?;

            let mut pending = second;
            loop {
                let item = match pending.take() {
                    Some(item) => item,
                    None => match items.next().transpose()? {
                        Some(item) => item,
                        None => break,
                    },
                };
                let (node, mut meta) = extract_doc_and_meta(&item, schema)?;
                meta.explicit_start = true;
                let followed = if is_empty_block_scalar(&node) {
                    pending = items.next().transpose()?;
                    pending.is_some()
                } else {
                    true
                };
                let _ = emit_doc_to(&node, &meta, indent, &mut writer, followed);
                let result = writer.finish();
                drop_yaml_node_iterative(node);
                result?;
            }
            Ok(None)
        }
    }
}

#[pyfunction]
#[pyo3(signature = (stream, *, schema=None))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn load(
    py: Python<'_>,
    stream: &Bound<'_, PyAny>,
    schema: Option<Py<Schema>>,
) -> PyResult<Py<PyAny>> {
    do_load(py, LoadSource::Stream(stream.clone()), schema, false)
}

#[pyfunction]
#[pyo3(signature = (text, *, schema=None))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn loads(
    py: Python<'_>,
    text: &Bound<'_, PyAny>,
    schema: Option<Py<Schema>>,
) -> PyResult<Py<PyAny>> {
    do_load(py, LoadSource::Text(coerce_text(text)?), schema, false)
}

#[pyfunction]
#[pyo3(signature = (stream, *, schema=None))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn load_all(
    py: Python<'_>,
    stream: &Bound<'_, PyAny>,
    schema: Option<Py<Schema>>,
) -> PyResult<Py<PyAny>> {
    do_load(py, LoadSource::Stream(stream.clone()), schema, true)
}

#[pyfunction]
#[pyo3(signature = (text, *, schema=None))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn loads_all(
    py: Python<'_>,
    text: &Bound<'_, PyAny>,
    schema: Option<Py<Schema>>,
) -> PyResult<Py<PyAny>> {
    do_load(py, LoadSource::Text(coerce_text(text)?), schema, true)
}

#[pyfunction]
#[pyo3(signature = (stream, *, schema=None))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn iter_load_all(
    py: Python<'_>,
    stream: &Bound<'_, PyAny>,
    schema: Option<Py<Schema>>,
) -> PyResult<Py<PyYamlIter>> {
    let error_slot: Arc<Mutex<Option<PyErr>>> = Arc::new(Mutex::new(None));
    let src = CharsSource::PyIo(PyIoCharsIter::new(
        stream.clone().unbind(),
        error_slot.clone(),
    ));
    make_iter(py, src, schema, Some(error_slot))
}

#[pyfunction]
#[pyo3(signature = (text, *, schema=None))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn iter_loads_all(
    py: Python<'_>,
    text: &Bound<'_, PyAny>,
    schema: Option<Py<Schema>>,
) -> PyResult<Py<PyYamlIter>> {
    let text = coerce_text(text)?;
    let src = CharsSource::Str(StringCharsIter::new(text));
    make_iter(py, src, schema, None)
}

#[pyfunction]
#[pyo3(signature = (doc, stream, *, schema=None, indent=Indent(2)))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn dump(
    doc: &Bound<'_, PyAny>,
    stream: &Bound<'_, PyAny>,
    schema: Option<Py<Schema>>,
    indent: Indent,
) -> PyResult<()> {
    freeze_schema(doc.py(), schema.as_ref());
    let sb = schema.as_ref().map(|s| s.bind(doc.py()));
    do_dump(doc, EmitSink::Stream(stream.clone()), sb, indent.0)?;
    Ok(())
}

#[pyfunction]
#[pyo3(signature = (doc, *, schema=None, indent=Indent(2)))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn dumps(doc: &Bound<'_, PyAny>, schema: Option<Py<Schema>>, indent: Indent) -> PyResult<String> {
    freeze_schema(doc.py(), schema.as_ref());
    let sb = schema.as_ref().map(|s| s.bind(doc.py()));
    Ok(do_dump(doc, EmitSink::String, sb, indent.0)?.unwrap_or_default())
}

#[pyfunction]
#[pyo3(signature = (docs, stream, *, schema=None, indent=Indent(2)))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn dump_all(
    py: Python<'_>,
    docs: &Bound<'_, PyAny>,
    stream: &Bound<'_, PyAny>,
    schema: Option<Py<Schema>>,
    indent: Indent,
) -> PyResult<()> {
    freeze_schema(py, schema.as_ref());
    let sb = schema.as_ref().map(|s| s.bind(py));
    do_dump_all(docs, EmitSink::Stream(stream.clone()), sb, indent.0)?;
    Ok(())
}

#[pyfunction]
#[pyo3(signature = (docs, *, schema=None, indent=Indent(2)))]
#[allow(clippy::needless_pass_by_value)] // pyfunction: PyO3 requires Option<Py<T>> by value
fn dumps_all(
    py: Python<'_>,
    docs: &Bound<'_, PyAny>,
    schema: Option<Py<Schema>>,
    indent: Indent,
) -> PyResult<String> {
    freeze_schema(py, schema.as_ref());
    let sb = schema.as_ref().map(|s| s.bind(py));
    Ok(do_dump_all(docs, EmitSink::String, sb, indent.0)?.unwrap_or_default())
}

/// The yarutsk module (private implementation, re-exported via `yarutsk/__init__.py`).
// PyO3 0.29 defaults to this setting, but keep the declaration explicit: the
// release matrix tests and publishes native free-threaded CPython wheels.
// The name must equal the extension module name; `#[pymodule]` references it.
#[allow(clippy::used_underscore_items)]
#[pymodule(gil_used = false)]
fn _yarutsk(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("YarutskError", m.py().get_type::<YarutskError>())?;
    m.add("ParseError", m.py().get_type::<ParseError>())?;
    m.add("LoaderError", m.py().get_type::<LoaderError>())?;
    m.add("DumperError", m.py().get_type::<DumperError>())?;
    m.add_class::<Schema>()?;
    m.add_class::<PyYamlNode>()?;
    m.add_class::<PyYamlScalar>()?;
    m.add_class::<PyYamlMapping>()?;
    m.add_class::<PyYamlSequence>()?;
    m.add_class::<PyYamlIter>()?;
    m.add_function(wrap_pyfunction!(load, m)?)?;
    m.add_function(wrap_pyfunction!(loads, m)?)?;
    m.add_function(wrap_pyfunction!(load_all, m)?)?;
    m.add_function(wrap_pyfunction!(loads_all, m)?)?;
    m.add_function(wrap_pyfunction!(iter_load_all, m)?)?;
    m.add_function(wrap_pyfunction!(iter_loads_all, m)?)?;
    m.add_function(wrap_pyfunction!(dump, m)?)?;
    m.add_function(wrap_pyfunction!(dumps, m)?)?;
    m.add_function(wrap_pyfunction!(dump_all, m)?)?;
    m.add_function(wrap_pyfunction!(dumps_all, m)?)?;
    Ok(())
}
