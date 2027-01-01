/// [`Epoch`] represents a unit of time that governs the lifetime of retired memory regions.
///
/// The global epoch cycles through `64` [`Epoch`] values in the inclusive range `0..=63`
/// instead of monotonically increasing, reducing the memory footprint of [`Epoch`] values.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct Epoch {
    /// Wrapping global epoch value.
    value: u8,
}

impl Epoch {
    /// The number of [`Epoch`] values.
    pub(super) const NUM_EPOCHS: u8 = 64;

    /// Returns the value three epoch advances after `self`, wrapping around if necessary.
    ///
    /// This computes a generation boundary; it does not advance the global epoch or wait for readers.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Epoch;
    ///
    /// let initial = Epoch::default();
    ///
    /// let next_generation = initial.next_generation();
    /// assert_eq!(next_generation, initial.next().next().next());
    /// ```
    #[inline]
    #[must_use]
    pub const fn next_generation(self) -> Epoch {
        self.next().next().next()
    }

    /// Checks whether `other` equals `self` or either of its next two epoch values.
    ///
    /// This comparison is directional and uses wrapping epoch values, so it is not commutative.
    /// A `false` result alone does not prove reclamation safety: `other` may be an older epoch
    /// or a value computed without observing global epoch progress.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Epoch;
    ///
    /// let initial = Epoch::default();
    ///
    /// let next_generation = initial.next_generation();
    /// assert!(initial.in_same_generation(initial.next().next()));
    /// assert!(!initial.in_same_generation(initial.next().next().next()));
    /// ```
    #[inline]
    #[must_use]
    pub const fn in_same_generation(self, other: Epoch) -> bool {
        other.value == self.value
            || other.value == self.next().value
            || other.value == self.next().next().value
    }

    /// Returns the next [`Epoch`] value.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Epoch;
    ///
    /// let initial = Epoch::default();
    ///
    /// let next = initial.next();
    /// assert!(initial < next);
    ///
    /// let next_prev = next.prev();
    /// assert_eq!(initial, next_prev);
    /// ```
    #[inline]
    #[must_use]
    pub const fn next(self) -> Epoch {
        Epoch {
            value: (self.value + 1) % Self::NUM_EPOCHS,
        }
    }

    /// Returns the previous [`Epoch`] value, wrapping around if necessary.
    ///
    /// # Examples
    ///
    /// ```
    /// use sdd::Epoch;
    ///
    /// let initial = Epoch::default();
    ///
    /// let prev = initial.prev();
    /// assert!(initial < prev);
    ///
    /// let prev_next = prev.next();
    /// assert_eq!(initial, prev_next);
    /// ```
    #[inline]
    #[must_use]
    pub const fn prev(self) -> Epoch {
        Epoch {
            value: (self.value + Self::NUM_EPOCHS - 1) % Self::NUM_EPOCHS,
        }
    }

    /// Constructs an [`Epoch`] from a [`u8`] value.
    #[inline]
    pub(super) const fn from_u8(value: u8) -> Epoch {
        Epoch { value }
    }

    /// Constructs an [`Epoch`] from the global epoch, which has more than `NUM_EPOCHS` values.
    #[inline]
    pub(super) const fn from_global(value: usize) -> Epoch {
        Self::from_u8(value.to_le_bytes()[0] % Self::NUM_EPOCHS)
    }

    /// Converts an [`Epoch`] into a [`u8`] value.
    #[inline]
    pub(super) const fn into_u8(epoch: Epoch) -> u8 {
        epoch.value
    }
}

impl TryFrom<u8> for Epoch {
    type Error = Epoch;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if value < Self::NUM_EPOCHS {
            Ok(Epoch { value })
        } else {
            Err(Epoch {
                value: value % Self::NUM_EPOCHS,
            })
        }
    }
}

impl From<Epoch> for u8 {
    #[inline]
    fn from(epoch: Epoch) -> Self {
        Epoch::into_u8(epoch)
    }
}
