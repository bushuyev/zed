use std::ops::Range;

use anyhow::{Result, bail, ensure};
use language::{Anchor, TextBufferSnapshot, ToOffset as _, TransactionId};

use super::algorithm::{self, AutomaticMerge, Sides};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Resolution {
    Unresolved,
    Partial,
    Automatic,
    Chosen,
    Manual,
}

impl Resolution {
    pub fn unresolved(self) -> bool {
        matches!(self, Self::Unresolved | Self::Partial)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Choice {
    Ours,
    Theirs,
    OursThenTheirs,
    TheirsThenOurs,
    Base,
    Manual,
    Reset,
    Compatible,
    Automatic,
}

pub(super) struct RegionSeed {
    pub range: Range<usize>,
    initial: String,
    sides: Sides,
    compatible: AutomaticMerge,
    automatic: AutomaticMerge,
}

pub(super) fn analyze(text: &str, stages: &Sides) -> Vec<RegionSeed> {
    let mut regions = Vec::new();
    let markers = algorithm::markers(text);
    if markers.regions.is_empty() && (stages.ours.is_none() || stages.theirs.is_none()) {
        regions.push(RegionSeed::new(
            0..text.len(),
            text.to_owned(),
            stages.clone(),
        ));
    } else {
        let sides = algorithm::index_regions(text, &markers.regions, stages);
        for (marker, sides) in markers.regions.into_iter().zip(sides) {
            let initial = text[marker.whole.clone()].to_owned();
            regions.push(RegionSeed::new(marker.whole, initial, sides));
        }
    }
    regions
}

impl RegionSeed {
    fn new(range: Range<usize>, initial: String, sides: Sides) -> Self {
        let compatible = algorithm::simple(&sides).map_or(AutomaticMerge::Ambiguous, |text| {
            AutomaticMerge::Resolved(text.to_owned())
        });
        let automatic = algorithm::merge(&sides, true);
        Self {
            range,
            initial,
            sides,
            compatible,
            automatic,
        }
    }

    pub fn track(self, snapshot: &TextBufferSnapshot) -> Region {
        let original = Revision {
            range: range_anchors(snapshot, self.range),
            text: self.initial,
            sides: self.sides,
            resolution: Resolution::Unresolved,
            edit: None,
        };
        Region {
            revisions: vec![original],
            compatible: self.compatible,
            automatic: self.automatic,
        }
    }
}

pub(super) fn range_anchors(snapshot: &TextBufferSnapshot, range: Range<usize>) -> Range<Anchor> {
    snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end)
}

pub(super) struct Region {
    pub revisions: Vec<Revision>,
    compatible: AutomaticMerge,
    automatic: AutomaticMerge,
}

pub(super) struct Revision {
    pub range: Range<Anchor>,
    pub text: String,
    pub sides: Sides,
    pub resolution: Resolution,
    pub edit: Option<TransactionId>,
}

pub(super) struct Replacement {
    pub range: Range<usize>,
    pub text: String,
    pub sides: Sides,
    pub resolution: Resolution,
}

impl Region {
    pub fn has_automatic_choice(&self, choice: Choice) -> bool {
        match choice {
            Choice::Compatible => !matches!(self.compatible, AutomaticMerge::Ambiguous),
            Choice::Automatic => !matches!(self.automatic, AutomaticMerge::Ambiguous),
            _ => false,
        }
    }

    pub fn current(&self, undone: impl Fn(TransactionId) -> bool) -> Option<&Revision> {
        self.revisions
            .iter()
            .rev()
            .find(|revision| !revision.edit.is_some_and(&undone))
    }

    pub fn prepare(
        &self,
        revision: &Revision,
        text: &TextBufferSnapshot,
        choice: Choice,
    ) -> Result<Option<Replacement>> {
        let start = revision.range.start.to_offset(text);
        let end = revision.range.end.to_offset(text);
        ensure!(start <= end, "the conflict boundaries changed");
        let range = start..end;
        let current = text.text_for_range(range.clone()).collect::<String>();
        if matches!(choice, Choice::Manual) {
            let markers = algorithm::markers(&current);
            ensure!(
                markers.regions.is_empty() && !markers.incomplete,
                "remove the conflict markers before accepting the edited result"
            );
            return Ok(Some(Replacement {
                range,
                text: current,
                sides: revision.sides.clone(),
                resolution: Resolution::Manual,
            }));
        }
        if current != revision.text || revision.resolution == Resolution::Manual {
            if matches!(choice, Choice::Compatible | Choice::Automatic) {
                return Ok(None);
            }
            bail!(
                "This region contains manual edits. Use Mark Conflict Resolved to keep your changes."
            );
        }
        let sides = &revision.sides;
        let (text, sides, resolution) = match choice {
            Choice::Compatible | Choice::Automatic => {
                if revision.resolution != Resolution::Unresolved {
                    return Ok(None);
                }
                let candidate = match choice {
                    Choice::Compatible => &self.compatible,
                    _ => &self.automatic,
                };
                match candidate {
                    AutomaticMerge::Resolved(text) => {
                        (text.clone(), sides.clone(), Resolution::Automatic)
                    }
                    AutomaticMerge::Partial { text, sides } => {
                        (text.clone(), sides.clone(), Resolution::Partial)
                    }
                    AutomaticMerge::Ambiguous => return Ok(None),
                }
            }
            Choice::Reset => {
                let Some(initial) = self.revisions.first() else {
                    return Ok(None);
                };
                (
                    initial.text.clone(),
                    initial.sides.clone(),
                    Resolution::Unresolved,
                )
            }
            _ => {
                let selected = match choice {
                    Choice::Ours => sides.ours.clone(),
                    Choice::Theirs => sides.theirs.clone(),
                    Choice::Base => sides.base.clone(),
                    Choice::OursThenTheirs => {
                        combine(sides.ours.as_deref(), sides.theirs.as_deref())
                    }
                    Choice::TheirsThenOurs => {
                        combine(sides.theirs.as_deref(), sides.ours.as_deref())
                    }
                    _ => None,
                };
                let Some(selected) = selected else {
                    bail!(
                        "This stage is absent or cannot be mapped safely. Use manual resolution or Git's file-level tools."
                    );
                };
                (selected, sides.clone(), Resolution::Chosen)
            }
        };
        Ok(Some(Replacement {
            range,
            text,
            sides,
            resolution,
        }))
    }
}

fn combine(first: Option<&str>, second: Option<&str>) -> Option<String> {
    let (first, second) = (first?, second?);
    if first == second {
        return Some(first.to_owned());
    }
    let delimiter = if !first.is_empty() && !first.ends_with('\n') && !second.is_empty() {
        "\n"
    } else {
        ""
    };
    Some(format!("{first}{delimiter}{second}"))
}
