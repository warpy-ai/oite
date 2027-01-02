//! Bind type arguments at a call. A type parameter in a function body
//! remains opaque. Only the signature at the call site is instantiated.

use super::*;

pub(super) fn param_types(ids: &[DeclId]) -> Rc<[Ty]> {
    ids.iter().copied().map(Ty::Param).collect()
}

/// Substitute by declaration, never by spelling. Leave named types as
/// references, substituting their arguments but not expanding their bodies.
pub(super) struct Subst<'a> {
    params: &'a [DeclId],
    args: &'a [Ty],
}

impl<'a> Subst<'a> {
    pub(super) fn new(params: &'a [DeclId], args: &'a [Ty]) -> Self {
        Self { params, args }
    }

    pub(super) fn ty(&self, ty: &Ty) -> Ty {
        if self.params.is_empty() {
            return ty.clone();
        }
        match ty {
            Ty::Param(id) => match self.params.iter().position(|p| p == id) {
                Some(i) => self.args.get(i).cloned().unwrap_or(Ty::Any),
                None => ty.clone(),
            },
            Ty::Array(elem) => Ty::array(self.ty(elem)),
            Ty::Tuple(elems) => Ty::Tuple(self.types(elems)),
            Ty::Union(members) => Ty::union(members.iter().map(|m| self.ty(m))),
            Ty::Object(obj) => Ty::Object(Rc::new(self.obj(obj))),
            Ty::Named(id, args) => Ty::Named(*id, self.types(args)),
            Ty::Function(sig) => Ty::Function(Rc::new(FnTy {
                type_params: sig.type_params.clone(),
                params: self.params(&sig.params),
                ret: self.ty(&sig.ret),
            })),
            _ => ty.clone(),
        }
    }

    fn types(&self, types: &[Ty]) -> Rc<[Ty]> {
        types.iter().map(|ty| self.ty(ty)).collect()
    }

    pub(super) fn prop(&self, prop: &Prop) -> Prop {
        Prop {
            ty: self.ty(&prop.ty),
            ..prop.clone()
        }
    }

    pub(super) fn obj(&self, obj: &ObjTy) -> ObjTy {
        ObjTy {
            props: obj.props.iter().map(|p| self.prop(p)).collect(),
            index: obj.index.as_ref().map(|ty| self.ty(ty)),
        }
    }

    pub(super) fn params(&self, params: &[Param]) -> Vec<Param> {
        params
            .iter()
            .map(|p| Param {
                ty: self.ty(&p.ty),
                ..p.clone()
            })
            .collect()
    }
}

impl Checker {
    /// Carry arguments through extends, e.g. Child<U> extends Parent<U[]>.
    pub(super) fn class_chain(
        &self,
        id: DeclId,
        args: Rc<[Ty]>,
    ) -> impl Iterator<Item = (DeclId, &ClassInfo, Rc<[Ty]>)> {
        let start = self.class(id).map(|info| (id, info, args));
        std::iter::successors(start, |(_, class, args)| {
            let parent = class.parent?;
            let sub = Subst::new(&class.type_params, args);
            Some((parent, self.class(parent)?, sub.types(&class.parent_args)))
        })
        .take(64)
    }

    pub(super) fn infer_args<'a>(
        &self,
        sig: &FnTy,
        actual: impl Iterator<Item = &'a Ty>,
    ) -> Rc<[Ty]> {
        let mut inferred = vec![None; sig.type_params.len()];
        for (i, ty) in actual.enumerate() {
            if let Some(pattern) = sig.param(i) {
                self.infer(&sig.type_params, &mut inferred, pattern, ty, 0);
            }
        }
        inferred
            .into_iter()
            .map(|ty| ty.unwrap_or(Ty::Any))
            .collect()
    }

    pub(super) fn instantiate(sig: &FnTy, args: &[Ty]) -> FnTy {
        let sub = Subst::new(&sig.type_params, args);
        FnTy {
            type_params: Vec::new(),
            params: sub.params(&sig.params),
            ret: sub.ty(&sig.ret),
        }
    }

    /// Infer from the argument into the parameter, not from the expected
    /// result. Later occurrences are checked against the first known type.
    fn infer(
        &self,
        ids: &[DeclId],
        inferred: &mut [Option<Ty>],
        pattern: &Ty,
        actual: &Ty,
        depth: usize,
    ) {
        if depth > 12 || matches!(actual, Ty::Any) {
            return;
        }
        let mut pair = |p: &Ty, a: &Ty| self.infer(ids, inferred, p, a, depth + 1);
        match (&self.expand(pattern), &self.expand(actual)) {
            (Ty::Param(id), _) => {
                if let Some(i) = ids.iter().position(|p| p == id) {
                    inferred[i].get_or_insert_with(|| actual.widened());
                }
            }
            (Ty::Union(members), a) if !a.is_nullish() => {
                let mut candidates = members.iter().filter(|m| !m.is_nullish());
                if let (Some(p), None) = (candidates.next(), candidates.next()) {
                    pair(p, a);
                }
            }
            (Ty::Function(p), Ty::Function(a)) if a.type_params.is_empty() => {
                for (p, a) in p.params.iter().zip(&a.params) {
                    pair(&p.ty, &a.ty);
                }
                pair(&p.ret, &a.ret);
            }
            (Ty::Array(p), Ty::Array(a)) => pair(p, a),
            (Ty::Array(p), Ty::Tuple(a)) => pair(p, &Ty::tuple_element(a)),
            (Ty::Named(p, ps), Ty::Named(a, args)) if p == a => {
                for (p, a) in ps.iter().zip(args.iter()) {
                    pair(p, a);
                }
            }
            (Ty::Tuple(ps), Ty::Tuple(args)) => {
                for (p, a) in ps.iter().zip(args.iter()) {
                    pair(p, a);
                }
            }
            (p @ (Ty::Object(_) | Ty::Named(..)), a) => {
                if let (Some(want), Some(have)) = (self.members(p), self.members(a)) {
                    for prop in &want.obj.props {
                        if let Some(found) = have.obj.get(&prop.name) {
                            pair(&prop.ty, &found.ty);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}
