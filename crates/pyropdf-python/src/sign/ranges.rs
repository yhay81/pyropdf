//! Private views of the opened file used by signature listing and verification.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use pyropdf_engine::sign::{self, ranges::SignedRanges};
use pyropdf_store::budget::{BudgetVec, LimitCode, SharedBudget};
use pyropdf_store::index::Index;
use pyropdf_store::version::Version;

use crate::document::_Document;
use crate::errors::limit_error;

/// One immutable view of the opened PDF; bytes and revision listings remain in the store.
#[pyclass(frozen, module = "pyropdf._core")]
pub struct _SignatureFile {
    opened: Version,
    budget: SharedBudget,
}

impl _SignatureFile {
    fn index(&self) -> &Index {
        self.opened
            .base()
            .file()
            .expect("signature file was constructed from an index")
    }
}

#[pymethods]
impl _SignatureFile {
    fn revision(&self, py: Python<'_>, end: i128) -> PyResult<Option<usize>> {
        crate::errors::boundary(|| {
            py.detach(|| {
                sign::ranges::revision(self.index(), end, &self.budget).map_err(|e| limit_error(&e))
            })
        })?
    }

    fn ranges(&self, raw: [i128; 4]) -> PyResult<_SignedRanges> {
        crate::errors::boundary(|| {
            let index = self.index();
            let ranges = SignedRanges::new(index.bytes().clone(), index.origin(), raw)
                .map_err(PyValueError::new_err)?;
            Ok(_SignedRanges {
                ranges,
                budget: self.budget.clone(),
            })
        })?
    }

    /// Classify later revisions of this same immutable file and share the verification budget.
    #[pyo3(signature = (revision))]
    fn modifications(&self, py: Python<'_>, revision: Option<usize>) -> PyResult<&'static str> {
        crate::errors::boundary(|| {
            let Some(revision) = revision else {
                return Ok("none");
            };
            py.detach(|| {
                pyropdf_engine::changes::classify_signature_modifications(
                    &self.opened,
                    revision,
                    &self.budget,
                )
                .map_err(|error| match error {
                    pyropdf_engine::changes::Error::Store(error) => {
                        crate::errors::store_error(&error)
                    }
                    pyropdf_engine::changes::Error::Pdf(message) => {
                        crate::errors::PdfError::new_err(message)
                    }
                })
            })
        })?
    }

    fn object_numbers(&self, py: Python<'_>) -> PyResult<Vec<u32>> {
        crate::errors::boundary(|| {
            py.detach(|| {
                let mut numbers = BudgetVec::new(&self.budget);
                for revision in self.index().revisions() {
                    for section in revision.sections() {
                        for (number, _) in section.listings() {
                            numbers.try_push(*number).map_err(|e| limit_error(&e))?;
                        }
                    }
                }
                Ok(numbers.into_vec())
            })
        })?
    }
}

/// The slices of the signed input, sharing the same owner and budget as the file that produced them.
#[pyclass(frozen, module = "pyropdf._core")]
pub struct _SignedRanges {
    ranges: SignedRanges,
    budget: SharedBudget,
}

#[pymethods]
impl _SignedRanges {
    #[getter]
    fn encloses_contents(&self) -> PyResult<bool> {
        crate::errors::boundary(|| self.ranges.encloses_contents())
    }

    fn contents<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        crate::errors::boundary(|| {
            let bytes = py
                .detach(|| self.ranges.contents(&self.budget))
                .map_err(super::sign_error)?;
            self.budget
                .charge(LimitCode::MemorySize, bytes.len() as u64)
                .map_err(|e| limit_error(&e))?;
            Ok(PyBytes::new(py, &bytes))
        })?
    }

    fn digest<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Option<Bound<'py, PyBytes>>> {
        crate::errors::boundary(|| {
            let result = py
                .detach(|| self.ranges.digest(name, &self.budget))
                .map_err(|e| limit_error(&e))?;
            Ok(result.map(|bytes| PyBytes::new(py, &bytes)))
        })?
    }

    // Legacy digest OIDs may only be supported by the runtime's OpenSSL provider.
    fn update_hash(&self, py: Python<'_>, update: &Bound<'_, PyAny>) -> PyResult<()> {
        crate::errors::boundary(|| {
            for part in self.ranges.parts() {
                for chunk in part.chunks(64 * 1024) {
                    let size = chunk.len() as u64;
                    self.budget
                        .charge(LimitCode::MemorySize, size)
                        .map_err(|e| limit_error(&e))?;
                    let result = update.call1((PyBytes::new(py, chunk),));
                    self.budget.release(LimitCode::MemorySize, size);
                    result?;
                }
            }
            Ok(())
        })?
    }

    // PureEdDSA with no signed attributes needs the actual signed message in one buffer.
    fn message<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        crate::errors::boundary(|| {
            let [first, second] = self.ranges.parts();
            let length = first.len() + second.len();
            self.budget
                .charge(LimitCode::MemorySize, length as u64)
                .map_err(|e| limit_error(&e))?;
            PyBytes::new_with(py, length, |out| {
                let (left, right) = out.split_at_mut(first.len());
                left.copy_from_slice(first);
                right.copy_from_slice(second);
                Ok(())
            })
        })?
    }
}

#[pyfunction]
pub fn document_file(document: &_Document) -> PyResult<Option<_SignatureFile>> {
    crate::errors::boundary(|| {
        let opened = document.reading()?.opened();
        Ok(opened
            .base()
            .file()
            .is_some_and(|index| !index.is_repaired())
            .then(|| _SignatureFile {
                opened,
                budget: document.budget(),
            }))
    })?
}
