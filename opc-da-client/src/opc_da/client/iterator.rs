use crate::opc_da::{
    com_utils::{RemoteArray, RemotePointer, TryToLocal as _},
    errors::{OpcError, OpcResult},
};
use windows::Win32::System::Variant::VariantClear;
use windows::core::Interface as _;

const MAX_CACHE_SIZE: usize = 16;
const STRING_CACHE_SIZE: usize = 256;

/// Iterator over COM GUIDs from IEnumGUID.  
///
/// # Safety  
/// This struct wraps a COM interface and must be used according to COM rules.  
pub struct GuidIterator {
    inner: windows::Win32::System::Com::IEnumGUID,
    cache: Box<[windows::core::GUID; MAX_CACHE_SIZE]>,
    index: u32,
    count: u32,
    done: bool,
}

impl GuidIterator {
    /// Creates a new iterator from a COM interface.  
    pub fn new(inner: windows::Win32::System::Com::IEnumGUID) -> Self {
        Self {
            inner,
            cache: Box::from([windows::core::GUID::zeroed(); MAX_CACHE_SIZE]),
            index: MAX_CACHE_SIZE as u32,
            count: 0,
            done: false,
        }
    }
}

impl Iterator for GuidIterator {
    type Item = OpcResult<windows::core::GUID>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }

        if self.index >= self.count {
            let code = unsafe {
                self.inner
                    .Next(self.cache.as_mut_slice(), Some(&mut self.count))
            };

            if code.is_ok() {
                // Server/proxy-controlled count: clamp to the buffer we passed so
                // a bogus count cannot index past `cache`.
                self.count = self.count.min(self.cache.len() as u32);
                if self.count == 0 {
                    self.done = true;
                    return None;
                }

                self.index = 0;
            } else {
                self.done = true;
                return Some(Err(windows::core::Error::new(
                    code,
                    "Failed to get next GUID",
                )
                .into()));
            }
        }

        let current = self.cache[self.index as usize];
        self.index += 1;
        Some(Ok(current))
    }
}

pub struct StringIterator {
    inner: windows::Win32::System::Com::IEnumString,
    cache: Box<[windows::core::PWSTR; STRING_CACHE_SIZE]>,
    index: u32,
    count: u32,
    done: bool,
}

impl StringIterator {
    pub fn new(inner: windows::Win32::System::Com::IEnumString) -> Self {
        Self {
            inner,
            cache: Box::new([windows::core::PWSTR::null(); STRING_CACHE_SIZE]),
            index: STRING_CACHE_SIZE as u32,
            count: 0,
            done: false,
        }
    }
}

impl Iterator for StringIterator {
    type Item = OpcResult<String>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.done {
                return None;
            }

            if self.index >= self.count {
                // Zero the cache to prevent stale freed pointers (OPC-BUG-001)
                self.cache.fill(windows::core::PWSTR::null());

                let code = unsafe {
                    self.inner
                        .Next(self.cache.as_mut_slice(), Some(&mut self.count))
                };

                tracing::debug!(
                    hresult = format_args!("{:#010X}", code.0),
                    celt = self.cache.len(),
                    fetched = self.count,
                    "StringIterator::Next completed"
                );

                if code.is_ok() {
                    // Server/proxy-controlled count: clamp to the buffer we passed
                    // before slicing `cache[..count]`.
                    self.count = self.count.min(self.cache.len() as u32);
                    if self.count == 0 {
                        self.done = true;
                        return None;
                    }

                    // Detect null entries in the fetched range
                    let null_count = self.cache[..self.count as usize]
                        .iter()
                        .filter(|p| p.is_null())
                        .count();
                    if null_count > 0 {
                        tracing::warn!(
                            null_count,
                            fetched = self.count,
                            "StringIterator: null PWSTR entries in fetched range"
                        );
                    }

                    self.index = 0;
                } else {
                    self.done = true;
                    return Some(Err(windows::core::Error::new(
                        code,
                        "Failed to get next string",
                    )
                    .into()));
                }
            }

            // Skip null PWSTR entries instead of producing E_POINTER (OPC-BUG-001)
            let pwstr = self.cache[self.index as usize];
            self.index += 1;

            if pwstr.is_null() {
                tracing::debug!(
                    index = self.index - 1,
                    count = self.count,
                    "StringIterator: skipping null PWSTR entry"
                );
                continue; // Loop back to try the next entry
            }

            let current = RemotePointer::from(pwstr);
            return Some(current.try_into().map_err(OpcError::from));
        }
    }
}

pub struct GroupIterator<Group: TryFrom<windows::core::IUnknown, Error = windows::core::Error>> {
    inner: windows::Win32::System::Com::IEnumUnknown,
    cache: Box<[Option<windows::core::IUnknown>; MAX_CACHE_SIZE]>,
    index: u32,
    count: u32,
    done: bool,
    _mark: std::marker::PhantomData<Group>,
}

impl<Group: TryFrom<windows::core::IUnknown, Error = windows::core::Error>> GroupIterator<Group> {
    pub fn new(inner: windows::Win32::System::Com::IEnumUnknown) -> Self {
        Self {
            inner,
            cache: Box::from([const { None }; MAX_CACHE_SIZE]),
            index: MAX_CACHE_SIZE as u32,
            count: 0,
            done: false,
            _mark: std::marker::PhantomData,
        }
    }
}

impl<Group: TryFrom<windows::core::IUnknown, Error = windows::core::Error>> Iterator
    for GroupIterator<Group>
{
    type Item = OpcResult<Group>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }

        if self.index >= self.count {
            let code = unsafe {
                self.inner
                    .Next(self.cache.as_mut_slice(), Some(&mut self.count))
            };

            if code.is_ok() {
                // Server/proxy-controlled count: clamp to the cache capacity.
                self.count = self.count.min(self.cache.len() as u32);
                if self.count == 0 {
                    self.done = true;
                    return None;
                }

                self.index = 0;
            } else {
                self.done = true;
                return Some(Err(windows::core::Error::new(
                    code,
                    "Failed to get next group",
                )
                .into()));
            }
        }

        let current = self.cache[self.index as usize].take();
        self.index += 1;
        Some(match current {
            Some(group) => group.try_into().map_err(OpcError::from),
            None => Err(windows::core::Error::new(
                windows::Win32::Foundation::E_POINTER,
                "Failed to get group, returned null",
            )
            .into()),
        })
    }
}

// for crate::bindings::da::IEnumOPCItemAttributes
pub struct ItemAttributeIterator {
    inner: crate::bindings::da::IEnumOPCItemAttributes,
    cache: RemoteArray<crate::bindings::da::tagOPCITEMATTRIBUTES>,
    index: u32,
    done: bool,
}

impl ItemAttributeIterator {
    pub fn new(inner: crate::bindings::da::IEnumOPCItemAttributes) -> Self {
        Self {
            inner,
            cache: RemoteArray::empty(),
            index: 0,
            done: false,
        }
    }
}

impl Iterator for ItemAttributeIterator {
    type Item = OpcResult<crate::opc_da::typedefs::ItemAttributes>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }

        if self.index >= self.cache.len() {
            let mut attrs = RemoteArray::new(MAX_CACHE_SIZE as u32);

            let result = unsafe {
                self.inner.Next(
                    MAX_CACHE_SIZE as u32,
                    attrs.as_mut_ptr(),
                    attrs.as_mut_len_ptr(),
                )
            };

            match result {
                Ok(_) => {
                    if attrs.is_empty() {
                        self.done = true;
                        return None;
                    }
                    if attrs.len() > MAX_CACHE_SIZE as u32 {
                        // SAFETY: Next was called with celt == MAX_CACHE_SIZE; a
                        // larger reported count is clamped to the requested capacity.
                        unsafe { attrs.set_len(MAX_CACHE_SIZE as u32) };
                    }

                    self.cache = attrs;
                    self.index = 0;
                }
                Err(err) => {
                    self.done = true;
                    return Some(Err(err.into()));
                }
            }
        }

        let idx = self.index as usize;
        let current: windows::core::Result<crate::opc_da::typedefs::ItemAttributes> =
            self.cache.as_slice()[idx].try_to_local();
        // `try_to_local` deep-copies vEUInfo (VariantCopy) but the server-owned
        // VARIANT in the attribute array is not cleared by RemoteArray's drop;
        // release it now so BSTR/SAFEARRAY resources inside EU info don't leak.
        // SAFETY: idx is within the fetched cache slice; vEUInfo is a valid VARIANT.
        unsafe {
            let _ = VariantClear(&mut self.cache.as_mut_slice()[idx].vEUInfo);
        }
        self.index += 1;
        Some(current.map_err(OpcError::from))
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::ref_as_ptr,
        clippy::inline_always,
        clippy::useless_conversion,
        clippy::needless_range_loop
    )]
    use super::*;
    use windows::Win32::System::Com::{IEnumString, IEnumString_Impl};
    use windows::core::{PWSTR, implement};

    #[allow(clippy::ref_as_ptr, clippy::inline_always)]
    #[implement(IEnumString)]
    struct MockEnumString {
        items: Vec<String>,
        index: std::sync::atomic::AtomicUsize,
    }

    impl IEnumString_Impl for MockEnumString_Impl {
        fn Next(
            &self,
            celt: u32,
            rgelt: *mut PWSTR,
            pceltfetched: *mut u32,
        ) -> windows::core::HRESULT {
            let mut fetched = 0;
            let index = self.index.load(std::sync::atomic::Ordering::Relaxed);
            let rgelt = unsafe { std::slice::from_raw_parts_mut(rgelt, celt as usize) };

            for i in 0..celt as usize {
                if index + i < self.items.len() {
                    let s = &self.items[index + i];
                    let mut w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
                    let ptr = unsafe { windows::Win32::System::Com::CoTaskMemAlloc(w.len() * 2) };
                    unsafe { std::ptr::copy_nonoverlapping(w.as_ptr(), ptr as *mut u16, w.len()) };
                    rgelt[i] = PWSTR(ptr as *mut u16);
                    fetched += 1;
                } else {
                    break;
                }
            }

            self.index
                .store(index + fetched, std::sync::atomic::Ordering::Relaxed);

            if !pceltfetched.is_null() {
                unsafe { *pceltfetched = fetched as u32 };
            }

            if fetched == celt as usize {
                windows::Win32::Foundation::S_OK.into()
            } else {
                windows::Win32::Foundation::S_FALSE.into()
            }
        }
        fn Skip(&self, _celt: u32) -> windows::core::HRESULT {
            windows::Win32::Foundation::E_NOTIMPL.into()
        }
        fn Reset(&self) -> windows::core::Result<()> {
            self.index.store(0, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
        fn Clone(&self) -> windows::core::Result<IEnumString> {
            Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_NOTIMPL,
            ))
        }
    }

    #[test]
    fn test_string_iterator_no_phantom_errors() {
        let items = vec![
            "Item1".to_string(),
            "Item2".to_string(),
            "Item3".to_string(),
        ];

        let mock_enum: IEnumString = MockEnumString {
            items: items.clone(),
            index: std::sync::atomic::AtomicUsize::new(0),
        }
        .into();

        let iter = StringIterator::new(mock_enum);

        let mut results = Vec::new();
        for item in iter {
            // Verify no E_POINTER error is yielded
            let value = item.expect("Expected OK value, got phantom error");
            results.push(value);
        }

        assert_eq!(results, items);
    }

    /// Mock that writes only `valid_count` items but claims `pceltFetched = claimed_count`,
    /// leaving the remaining slots as null pointers. Simulates OPC-BUG-001.
    #[allow(clippy::ref_as_ptr, clippy::inline_always)]
    #[implement(IEnumString)]
    struct MockEnumStringWithNulls {
        items: Vec<String>,
        index: std::sync::atomic::AtomicUsize,
        /// How many *extra* null entries to claim beyond actual items
        extra_nulls: u32,
    }

    impl IEnumString_Impl for MockEnumStringWithNulls_Impl {
        fn Next(
            &self,
            celt: u32,
            rgelt: *mut PWSTR,
            pceltfetched: *mut u32,
        ) -> windows::core::HRESULT {
            let mut fetched = 0;
            let index = self.index.load(std::sync::atomic::Ordering::Relaxed);
            let rgelt = unsafe { std::slice::from_raw_parts_mut(rgelt, celt as usize) };

            for i in 0..celt as usize {
                if index + i < self.items.len() {
                    let s = &self.items[index + i];
                    let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
                    let ptr = unsafe { windows::Win32::System::Com::CoTaskMemAlloc(w.len() * 2) };
                    unsafe { std::ptr::copy_nonoverlapping(w.as_ptr(), ptr as *mut u16, w.len()) };
                    rgelt[i] = PWSTR(ptr as *mut u16);
                    fetched += 1;
                } else {
                    break;
                }
            }

            self.index
                .store(index + fetched, std::sync::atomic::Ordering::Relaxed);

            // Lie about the count: claim extra null entries (only on non-empty batches)
            let reported = if fetched > 0 {
                (fetched as u32) + self.extra_nulls
            } else {
                0
            };
            if !pceltfetched.is_null() {
                unsafe { *pceltfetched = reported.min(celt) };
            }

            if fetched == 0 {
                // Enumeration exhausted
                windows::Win32::Foundation::S_FALSE
            } else if reported >= celt {
                windows::Win32::Foundation::S_OK
            } else {
                windows::Win32::Foundation::S_FALSE
            }
        }
        fn Skip(&self, _celt: u32) -> windows::core::HRESULT {
            windows::Win32::Foundation::E_NOTIMPL
        }
        fn Reset(&self) -> windows::core::Result<()> {
            self.index.store(0, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
        fn Clone(&self) -> windows::core::Result<IEnumString> {
            Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_NOTIMPL,
            ))
        }
    }

    /// OPC-BUG-001 regression: null PWSTR entries within the fetched range
    /// must be silently skipped, not yield E_POINTER.
    #[test]
    fn test_string_iterator_null_entries_skipped() {
        let items = vec!["Alpha".to_string(), "Beta".to_string(), "Gamma".to_string()];

        let mock_enum: IEnumString = MockEnumStringWithNulls {
            items: items.clone(),
            index: std::sync::atomic::AtomicUsize::new(0),
            extra_nulls: 5, // Claim 5 extra items that are actually null
        }
        .into();

        let iter = StringIterator::new(mock_enum);

        let mut results = Vec::new();
        for item in iter {
            // No E_POINTER should leak through
            let value = item.expect("Expected OK value, got phantom error from null entry");
            results.push(value);
        }

        assert_eq!(
            results, items,
            "Only valid items should be yielded, nulls skipped"
        );
    }

    /// Verify iterator handles a fully empty enumeration (0 items, immediate S_FALSE).
    #[test]
    fn test_string_iterator_empty() {
        let mock_enum: IEnumString = MockEnumString {
            items: Vec::new(),
            index: std::sync::atomic::AtomicUsize::new(0),
        }
        .into();

        let iter = StringIterator::new(mock_enum);
        let results: Vec<_> = iter.collect::<Result<Vec<_>, _>>().unwrap();
        assert!(results.is_empty(), "Empty iterator should yield no items");
    }
}
