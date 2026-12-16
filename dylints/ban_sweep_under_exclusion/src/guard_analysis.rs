//! Conservative initialized-guard dataflow over the compiler's control-flow graph.
use super::guard_types::Scope;
use rustc_hir::def_id::LocalDefId;
use rustc_lint::LateContext;
use rustc_middle::{mir, ty};

pub(super) fn check<'tcx>(
    cx: &LateContext<'tcx>,
    owner: LocalDefId,
    cache: &mut super::effects::Cache<'tcx>,
) {
    let receive_owner = super::index_clear_policy::receive_owner(cx, owner.to_def_id());
    use rustc_mir_dataflow::{move_paths::MoveData, Analysis};
    let (stored, _) = cx.tcx.mir_promoted(owner);
    let (mut owned, frame, aliases, suspensions, borrowed_ownership, ownership_leaves) = if stored
        .is_stolen()
    {
        let prepared = match super::runtime_mir::prepare(cx, cx.tcx.optimized_mir(owner).clone()) {
            Ok(prepared) => prepared,
            Err(message) => {
                super::emit(cx, cx.tcx.def_span(owner), message);
                return;
            }
        };
        let suspension_count = count_suspensions(&prepared.body, prepared.suspensions.len());
        if receive_owner && suspension_count > 1 {
            super::emit(
                cx,
                cx.tcx.def_span(owner),
                "index Clear receive permits only its bounded commit wait",
            );
        }
        let borrowed_ownership = has_borrowed_guard(
            cx,
            &prepared.body,
            Scope::Ownership,
            &prepared.aliases,
            prepared.frame,
        );
        let ownership_leaves = collect_leaves(
            cx,
            &prepared.body,
            Scope::Ownership,
            &prepared.aliases,
            cache,
        );
        if !receive_owner && ownership_leaves.is_empty() && !borrowed_ownership {
            return;
        }
        (
            prepared.body,
            prepared.frame,
            prepared.aliases,
            prepared.suspensions,
            borrowed_ownership,
            ownership_leaves,
        )
    } else {
        let (suspension_count, borrowed_ownership, ownership_leaves, cloned) = {
            let body = stored.borrow();
            let suspension_count = count_suspensions(&body, 0);
            let borrowed_ownership = has_borrowed_guard(cx, &body, Scope::Ownership, &[], None);
            let ownership_leaves = collect_leaves(cx, &body, Scope::Ownership, &[], cache);
            let cloned = if !receive_owner && ownership_leaves.is_empty() && !borrowed_ownership {
                None
            } else {
                Some((*body).clone())
            };
            (
                suspension_count,
                borrowed_ownership,
                ownership_leaves,
                cloned,
            )
        };
        if receive_owner && suspension_count > 1 {
            super::emit(
                cx,
                cx.tcx.def_span(owner),
                "index Clear receive permits only its bounded commit wait",
            );
        }
        let Some(owned) = cloned else {
            return;
        };
        (
            owned,
            None,
            Vec::new(),
            Vec::new(),
            borrowed_ownership,
            ownership_leaves,
        )
    };
    // Borrow checking has imaginary edges that bypass real moves/drops.
    // Analyze execution paths, preserving the original MIR for the compiler.
    for block in owned.basic_blocks.as_mut() {
        let Some(terminator) = &mut block.terminator else {
            continue;
        };
        if let mir::TerminatorKind::FalseEdge { real_target, .. }
        | mir::TerminatorKind::FalseUnwind { real_target, .. } = terminator.kind
        {
            terminator.kind = mir::TerminatorKind::Goto {
                target: real_target,
            };
        }
    }
    let leaf_sets = [
        collect_leaves(cx, &owned, Scope::Critical, &aliases, cache),
        collect_leaves(cx, &owned, Scope::Any, &aliases, cache),
        ownership_leaves,
    ];
    // Fake reads register exact move paths without any initialization/move
    // effects. Their block has no predecessors and never executes.
    let mut declarations = mir::BasicBlockData::new(
        Some(mir::Terminator {
            source_info: mir::SourceInfo::outermost(owned.span),
            attributes: Default::default(),
            kind: mir::TerminatorKind::Unreachable,
        }),
        false,
    );
    for place in leaf_sets.iter().flatten() {
        declarations.statements.push(mir::Statement::new(
            mir::SourceInfo::outermost(owned.span),
            mir::StatementKind::FakeRead(Box::new((mir::FakeReadCause::ForMatchGuard, *place))),
        ));
    }
    owned.basic_blocks.as_mut().push(declarations);
    super::dead_drop_edges::prune(cx, &mut owned, frame);
    let body = &owned;
    let data = MoveData::gather_moves(body, cx.tcx, |_| true);
    let borrowed = [
        has_borrowed_guard(cx, body, Scope::Critical, &aliases, frame),
        has_borrowed_guard(cx, body, Scope::Any, &aliases, frame),
        borrowed_ownership,
    ];
    let mut sets = Vec::new();
    for leaves in leaf_sets {
        let mut guards = Vec::new();
        for leaf in leaves {
            let index = match data.rev_lookup.find(leaf.as_ref()) {
                rustc_mir_dataflow::move_paths::LookupResult::Exact(index)
                | rustc_mir_dataflow::move_paths::LookupResult::Parent(Some(index)) => index,
                rustc_mir_dataflow::move_paths::LookupResult::Parent(None) => continue,
            };
            if !guards.contains(&index) {
                guards.push(index);
            }
        }
        sets.push(guards);
    }
    if !receive_owner && sets[2].is_empty() && !borrowed[2] {
        return;
    }
    let mut cursor = super::guard_initialization::GuardInitialization::new(cx.tcx, body, &data)
        .with_frame(frame)
        .iterate_to_fixpoint(cx.tcx, body, None)
        .into_results_cursor(body);
    for (block, value) in body.basic_blocks.iter_enumerated() {
        let terminator = value.terminator();
        cursor.seek_before_primary_effect(mir::Location {
            block,
            statement_index: value.statements.len(),
        });
        if !receive_owner
            && !borrowed[2]
            && !sets[2].iter().any(|guard| cursor.get().contains(*guard))
        {
            continue;
        }
        // The sealed receive owner is independently checked in HIR: its only
        // await must be timeout(bound, self.commit), with no nested async body.
        // Its timeout result can mention a token on MIR's Pending path, but no
        // dequeued token exists until that sole suspension has completed.
        if (suspensions.contains(&block)
            || matches!(terminator.kind, mir::TerminatorKind::Yield { .. }))
            && !receive_owner
            && (borrowed[0] || sets[0].iter().any(|guard| cursor.get().contains(*guard)))
        {
            super::emit(
                cx,
                terminator.source_info.span,
                "short publication or store exclusion must not cross suspension",
            );
            continue;
        }
        // Automatic destruction releases owned fields in declaration order. Its own
        // first guard must not be counted through later capture destruction.
        // Any borrowed or separately held guard still prevents this proof.
        if let Some(place) =
            super::ordered_drop::owned_place(cx, body, terminator).filter(|_| !receive_owner)
        {
            let value = place.ty(&body.local_decls, cx.tcx).ty;
            let all_inside = !borrowed[1]
                && sets[1].iter().all(|guard| {
                    let held = data.move_paths[*guard].place;
                    !cursor.get().contains(*guard)
                        || (held.local == place.local
                            && held.projection.starts_with(place.projection))
                });
            if all_inside
                && [Scope::Critical, Scope::Any]
                    .into_iter()
                    .all(|scope| super::ordered_drop::safe(cx, value, scope, cache))
            {
                continue;
            }
        }
        // Pre-elaboration MIR retains drops of already moved values. They
        // cannot execute a destructor and must not manufacture cleanup work.
        if let mir::TerminatorKind::Drop { place, .. } = &terminator.kind {
            if super::completed_future::at_drop(cx, body, block, *place) {
                continue;
            }
            match data.rev_lookup.find(place.as_ref()) {
                rustc_mir_dataflow::move_paths::LookupResult::Exact(index)
                | rustc_mir_dataflow::move_paths::LookupResult::Parent(Some(index))
                    if !cursor.get().contains(index) =>
                {
                    continue
                }
                _ => {}
            }
        }
        let effects = match &terminator.kind {
            mir::TerminatorKind::Call { func, .. } => {
                super::effects::call(cx, func.ty(&body.local_decls, cx.tcx), cache.reset())
            }
            mir::TerminatorKind::Drop { place, .. } => {
                super::drop_paths::live_types(cx, body, *place, |place| {
                    match data.rev_lookup.find(place.as_ref()) {
                        rustc_mir_dataflow::move_paths::LookupResult::Exact(index)
                        | rustc_mir_dataflow::move_paths::LookupResult::Parent(Some(index)) => {
                            cursor.get().contains(index)
                        }
                        rustc_mir_dataflow::move_paths::LookupResult::Parent(None) => true,
                    }
                })
                .into_iter()
                .fold(0, |effects, value| {
                    effects | super::effects::drop_value(cx, value, cache.reset(), &mut Vec::new())
                })
            }
            _ => continue,
        };
        // Direct resolved leak symbols already receive the HIR diagnostic.
        // Instantiated helper summaries still need the caller's guard state.
        if effects == super::effects::ESCAPE {
            if let mir::TerminatorKind::Call { func, .. } = &terminator.kind {
                if super::guard_escapes::leaks(cx, func.ty(&body.local_decls, cx.tcx)) {
                    continue;
                }
            }
        }
        let index = if effects & super::effects::ESCAPE != 0 {
            2
        } else if effects & (super::effects::SWEEP | super::effects::UNKNOWN) != 0 {
            1
        } else if effects & super::effects::BULK != 0 {
            0
        } else {
            continue;
        };
        let transferred = super::checked_transfer::moves(
            cx,
            body,
            terminator,
            [Scope::Critical, Scope::Any, Scope::Ownership][index],
            cache,
        );
        if (receive_owner
            && effects & (super::effects::BULK | super::effects::SWEEP | super::effects::UNKNOWN)
                != 0)
            || borrowed[index]
            || sets[index].iter().any(|guard| {
                let held = data.move_paths[*guard].place;
                cursor.get().contains(*guard)
                    && !transferred.iter().any(|moved| {
                        moved.local == held.local && held.projection.starts_with(moved.projection)
                    })
            })
        {
            let mut notes = vec![format!(
                "effects: {}{}{}{}",
                if effects & super::effects::BULK != 0 {
                    "bulk "
                } else {
                    ""
                },
                if effects & super::effects::SWEEP != 0 {
                    "sweep "
                } else {
                    ""
                },
                if effects & super::effects::UNKNOWN != 0 {
                    "unknown "
                } else {
                    ""
                },
                if effects & super::effects::ESCAPE != 0 {
                    "escape"
                } else {
                    ""
                },
            )];
            if let mir::TerminatorKind::Call { func, .. } = &terminator.kind {
                notes.push(format!("callee: {}", func.ty(&body.local_decls, cx.tcx)));
            }
            if let mir::TerminatorKind::Drop { place, .. } = &terminator.kind {
                notes.push(format!(
                    "dropped: {place:?}: {}",
                    place.ty(&body.local_decls, cx.tcx).ty
                ));
            }
            if borrowed[index] {
                notes.push("held: borrowed guard argument or frame".to_owned());
            }
            for guard in &sets[index] {
                if cursor.get().contains(*guard) {
                    let held = data.move_paths[*guard].place;
                    notes.push(format!(
                        "held: {held:?}: {}",
                        held.ty(&body.local_decls, cx.tcx).ty
                    ));
                }
            }
            super::emit_explained(
                cx,
                terminator.source_info.span,
                if effects & super::effects::ESCAPE != 0 {
                    "exclusion ownership must not be leaked or erased"
                } else {
                    "slow filesystem work retains publication or store exclusion"
                },
                notes,
            );
        }
    }
}

fn count_suspensions(body: &mir::Body<'_>, rewritten: usize) -> usize {
    body.basic_blocks
        .iter()
        .filter(|block| {
            block.terminator.as_ref().is_some_and(|terminator| {
                matches!(terminator.kind, mir::TerminatorKind::Yield { .. })
            })
        })
        .count()
        .max(rewritten)
}

fn collect_leaves<'tcx>(
    cx: &LateContext<'tcx>,
    body: &mir::Body<'tcx>,
    scope: Scope,
    aliases: &[mir::Local],
    cache: &mut super::effects::Cache<'tcx>,
) -> Vec<mir::Place<'tcx>> {
    let mut leaves = Vec::new();
    for (local, declaration) in body.local_decls.iter_enumerated() {
        if !aliases.contains(&local) {
            guard_leaves(
                cx,
                declaration.ty,
                mir::Place::from(local),
                scope,
                &mut leaves,
                cache,
            );
        }
    }
    let mut collector = GuardPlaces {
        cx,
        body,
        scope,
        aliases,
        leaves: &mut leaves,
        cache,
    };
    rustc_middle::mir::visit::Visitor::visit_body(&mut collector, body);
    let mut unique = std::collections::HashSet::new();
    leaves.retain(|leaf| unique.insert(*leaf));
    leaves
}

fn has_borrowed_guard<'tcx>(
    cx: &LateContext<'tcx>,
    body: &mir::Body<'tcx>,
    scope: Scope,
    aliases: &[mir::Local],
    frame: Option<mir::Local>,
) -> bool {
    // Dropping/moving a reference never releases its caller-owned guard.
    body.args_iter().any(|local| {
        !aliases.contains(&local)
            && super::guard_types::borrowed(cx, body.local_decls[local].ty, scope, &mut Vec::new())
    }) || frame.is_some_and(|local| {
        super::guard_types::borrowed(cx, body.local_decls[local].ty, scope, &mut Vec::new())
    })
}

// Query guard leaves rather than initialized wrapper roots. Moving one field
// must not erase its sibling, and a moved-out Result must not retain a phantom
// guard. Untracked leaves conservatively use the compiler's nearest parent.
fn guard_leaves<'tcx>(
    cx: &LateContext<'tcx>,
    value: ty::Ty<'tcx>,
    place: mir::Place<'tcx>,
    scope: Scope,
    leaves: &mut Vec<mir::Place<'tcx>>,
    cache: &mut super::effects::Cache<'tcx>,
) {
    if !cache.contains_guard(cx, value, scope) {
        return;
    }
    let fields = match value.kind() {
        ty::Tuple(fields) => Some(*fields),
        ty::Closure(_, args) => Some(args.as_closure().upvar_tys()),
        ty::Coroutine(_, args) => Some(args.as_coroutine().upvar_tys()),
        _ => None,
    };
    if let Some(fields) = fields {
        for (index, field) in fields.iter().enumerate() {
            guard_leaves(
                cx,
                field,
                place.project_deeper(
                    &[mir::ProjectionElem::Field(
                        rustc_abi::FieldIdx::from_usize(index),
                        field,
                    )],
                    cx.tcx,
                ),
                scope,
                leaves,
                cache,
            );
        }
        return;
    }
    if let ty::Adt(adt, arguments) = value.kind() {
        let name = cx.tcx.item_name(adt.did());
        let transparent = super::guard_types::direct(cx, adt.did()).is_none()
            && (adt.did().is_local()
                || (cx.tcx.crate_name(adt.did().krate).as_str() == "core"
                    && matches!(name.as_str(), "Option" | "Result")));
        if transparent {
            for (variant, definition) in adt.variants().iter_enumerated() {
                let base = if adt.is_enum() {
                    place.project_deeper(&[mir::ProjectionElem::Downcast(None, variant)], cx.tcx)
                } else {
                    place
                };
                for (index, field) in definition.fields.iter_enumerated() {
                    let field = field.ty(cx.tcx, arguments).skip_norm_wip();
                    guard_leaves(
                        cx,
                        field,
                        base.project_deeper(&[mir::ProjectionElem::Field(index, field)], cx.tcx),
                        scope,
                        leaves,
                        cache,
                    );
                }
            }
            return;
        }
    }
    leaves.push(place);
}

struct GuardPlaces<'a, 'tcx> {
    cx: &'a LateContext<'tcx>,
    body: &'a mir::Body<'tcx>,
    scope: Scope,
    aliases: &'a [mir::Local],
    leaves: &'a mut Vec<mir::Place<'tcx>>,
    cache: &'a mut super::effects::Cache<'tcx>,
}
impl<'tcx> mir::visit::Visitor<'tcx> for GuardPlaces<'_, 'tcx> {
    fn visit_place(
        &mut self,
        place: &mir::Place<'tcx>,
        context: mir::visit::PlaceContext,
        location: mir::Location,
    ) {
        if !self.aliases.contains(&place.local) {
            guard_leaves(
                self.cx,
                place.ty(&self.body.local_decls, self.cx.tcx).ty,
                *place,
                self.scope,
                self.leaves,
                self.cache,
            );
        }
        self.super_place(place, context, location);
    }
}
