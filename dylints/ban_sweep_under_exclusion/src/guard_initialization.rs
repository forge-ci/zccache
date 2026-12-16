//! Compiler move/drop effects with enum-edge refinement enabled for this lint.
//! rustc gates its own enum refinement on a code-generation experiment. The
//! lint must preserve Result/Option branch knowledge without changing that flag.
use rustc_abi::VariantIdx;
use rustc_middle::{mir, ty};
use rustc_mir_dataflow::{
    impls::MaybeInitializedPlaces,
    move_paths::{MoveData, MovePathIndex},
    Analysis, GenKill, SwitchTargetIndex,
};
use std::collections::HashMap;

struct SwitchEntry {
    paths: Vec<(MovePathIndex, VariantIdx)>,
    variants: Vec<VariantIdx>,
}

pub(super) struct GuardInitialization<'a, 'tcx> {
    inner: MaybeInitializedPlaces<'a, 'tcx>,
    data: &'a MoveData<'tcx>,
    frame: Option<mir::Local>,
    switch_by_block: HashMap<mir::BasicBlock, usize>,
    switch_entries: Vec<SwitchEntry>,
}
impl<'a, 'tcx> GuardInitialization<'a, 'tcx> {
    pub(super) fn new(
        tcx: ty::TyCtxt<'tcx>,
        body: &'a mir::Body<'tcx>,
        data: &'a MoveData<'tcx>,
    ) -> Self {
        let mut downcast_paths: HashMap<
            (mir::Local, &'tcx [mir::PlaceElem<'tcx>]),
            Vec<(MovePathIndex, VariantIdx)>,
        > = HashMap::new();
        for (index, path) in data.move_paths.iter_enumerated() {
            let projection = path.place.projection.as_slice();
            for (pos, elem) in projection.iter().enumerate() {
                if let mir::ProjectionElem::Downcast(_, variant) = *elem {
                    downcast_paths
                        .entry((path.place.local, &projection[..pos]))
                        .or_default()
                        .push((index, variant));
                }
            }
        }
        let mut switch_by_block = HashMap::new();
        let mut switch_entries = Vec::new();
        if !downcast_paths.is_empty() {
            for (block, block_data) in body.basic_blocks.iter_enumerated() {
                let Some(terminator) = &block_data.terminator else {
                    continue;
                };
                let mir::TerminatorKind::SwitchInt { discr, targets } = &terminator.kind else {
                    continue;
                };
                if let Some(entry) =
                    build_switch_entry(tcx, body, block_data, targets, discr, &downcast_paths)
                {
                    let idx = switch_entries.len();
                    switch_entries.push(entry);
                    switch_by_block.insert(block, idx);
                }
            }
        }
        Self {
            inner: MaybeInitializedPlaces::new(tcx, body, data),
            data,
            frame: None,
            switch_by_block,
            switch_entries,
        }
    }
    pub(super) fn with_frame(mut self, frame: Option<mir::Local>) -> Self {
        self.frame = frame;
        self
    }
}

fn build_switch_entry<'tcx>(
    tcx: ty::TyCtxt<'tcx>,
    body: &mir::Body<'tcx>,
    block_data: &mir::BasicBlockData<'tcx>,
    targets: &mir::SwitchTargets,
    discr: &mir::Operand<'tcx>,
    downcast_paths: &HashMap<
        (mir::Local, &'tcx [mir::PlaceElem<'tcx>]),
        Vec<(MovePathIndex, VariantIdx)>,
    >,
) -> Option<SwitchEntry> {
    let discr = discr.place()?;
    for statement in block_data.statements.iter().rev() {
        let mir::StatementKind::Assign(assignment) = &statement.kind else {
            continue;
        };
        let (target, value) = &**assignment;
        if *target != discr {
            continue;
        }
        let mir::Rvalue::Discriminant(place) = value else {
            return None;
        };
        let paths = downcast_paths.get(&(place.local, place.projection.as_slice()))?;
        let value = place.ty(&body.local_decls, tcx).ty;
        let ty::Adt(definition, _) = value.kind() else {
            return None;
        };
        if !definition.is_enum() {
            return None;
        }
        let discrs: HashMap<u128, VariantIdx> = definition
            .discriminants(tcx)
            .map(|(index, discriminant)| (discriminant.val, index))
            .collect();
        let mut variants = Vec::new();
        for (value, _) in targets.iter() {
            variants.push(*discrs.get(&value)?);
        }
        return Some(SwitchEntry {
            paths: paths.clone(),
            variants,
        });
    }
    None
}

impl<'a, 'tcx> Analysis<'tcx> for GuardInitialization<'a, 'tcx> {
    type Domain = <MaybeInitializedPlaces<'a, 'tcx> as Analysis<'tcx>>::Domain;
    type SwitchIntData = usize;
    const NAME: &'static str = "initialized_exclusion_guards";
    fn bottom_value(&self, body: &mir::Body<'tcx>) -> Self::Domain {
        self.inner.bottom_value(body)
    }
    fn initialize_start_block(&self, body: &mir::Body<'tcx>, state: &mut Self::Domain) {
        self.inner.initialize_start_block(body, state);
        if let Some(frame) = self.frame {
            for (index, path) in self.data.move_paths.iter_enumerated() {
                if path.place.local == frame {
                    state.gen_(index);
                }
            }
        }
    }
    fn apply_primary_statement_effect(
        &self,
        state: &mut Self::Domain,
        statement: &mir::Statement<'tcx>,
        location: mir::Location,
    ) {
        self.inner
            .apply_primary_statement_effect(state, statement, location);
    }
    fn apply_primary_terminator_effect<'mir>(
        &self,
        state: &mut Self::Domain,
        terminator: &'mir mir::Terminator<'tcx>,
        location: mir::Location,
    ) {
        self.inner
            .apply_primary_terminator_effect(state, terminator, location)
    }
    fn apply_call_return_effect(
        &self,
        state: &mut Self::Domain,
        block: mir::BasicBlock,
        places: mir::CallReturnPlaces<'_, 'tcx>,
    ) {
        self.inner.apply_call_return_effect(state, block, places);
    }
    fn get_switch_int_data(
        &self,
        block: mir::BasicBlock,
        _targets: &mir::SwitchTargets,
        _discr: &mir::Operand<'tcx>,
    ) -> Option<Self::SwitchIntData> {
        self.switch_by_block.get(&block).copied()
    }
    fn apply_switch_int_edge_effect(
        &self,
        state: &mut Self::Domain,
        data: &mut Self::SwitchIntData,
        target: SwitchTargetIndex,
    ) {
        let entry = &self.switch_entries[*data];
        for &(index, variant) in &entry.paths {
            let inactive = match target {
                SwitchTargetIndex::Normal(target) => entry.variants[target] != variant,
                SwitchTargetIndex::Otherwise => entry.variants.contains(&variant),
            };
            if inactive {
                state.kill(index);
            }
        }
    }
}

impl<'tcx> rustc_mir_dataflow::move_paths::HasMoveData<'tcx> for GuardInitialization<'_, 'tcx> {
    fn move_data(&self) -> &MoveData<'tcx> {
        self.data
    }
}
