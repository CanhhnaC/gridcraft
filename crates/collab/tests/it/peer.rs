//! A replica with its model, as a host drives one: every edit is flushed, every update received is
//! applied, and after each the model must equal a model read fresh from the document.

use std::sync::Arc;

use gridcraft_collab::{Link, Replica, View};
use gridcraft_model::Workbook;

pub struct Peer {
    pub replica: Replica,
    pub model: Arc<Workbook>,
}

impl Peer {
    pub fn seed(wb: Workbook) -> Peer {
        let (replica, _) = Replica::seed(Link::new(), Arc::new(wb)).expect("seed");
        let model = replica.synced().clone();
        let peer = Peer { replica, model };
        peer.check("seed");
        peer
    }

    pub fn join(snapshot: &[u8]) -> Peer {
        let link = Link::new();
        link.import(snapshot).expect("snapshot");
        let (replica, model) = Replica::join(link, |_| {}).expect("join");
        let peer = Peer { replica, model };
        peer.check("join");
        peer
    }

    pub fn snapshot(&self) -> Vec<u8> {
        self.replica.link().snapshot().expect("snapshot")
    }

    pub fn edit(&mut self, f: impl FnOnce(&mut Workbook)) {
        let mut wb = (*self.model).clone();
        f(&mut wb);
        self.model = Arc::new(wb);
        self.sync("edit");
    }

    pub fn take(&self) -> Option<Vec<u8>> {
        self.replica.link().take_local()
    }

    pub fn receive(&mut self, bytes: &[u8]) {
        self.replica.link().import(bytes).expect("import");
        self.sync("receive");
    }

    /// Flushes, then applies what arrived. An apply must not write to the document: what it
    /// takes in is never sent back out.
    pub fn sync(&mut self, at: &str) {
        self.replica.flush(&self.model).expect("flush");
        if !self.replica.pending() {
            self.check(&format!("{at}: flush"));
            return;
        }
        let version = self.replica.link().doc().oplog_vv();
        let peer = self.replica.link().peer();
        if let Some(model) = self.replica.apply(&self.model, |_, _| {}).expect("apply") {
            self.model = model;
        }
        assert_eq!(self.replica.link().doc().oplog_vv().get(&peer), version.get(&peer), "{at}: an apply wrote to the document");
        self.check(&format!("{at}: apply"));
    }

    /// The main check: the model equals the model read fresh from the document.
    pub fn check(&self, at: &str) {
        let here = View::of(&self.model);
        let fresh = View::of(&self.replica.materialize());
        if let Some(d) = here.difference(&fresh) {
            panic!("{at}: the model and the document differ at {d}");
        }
    }

    pub fn view(&self) -> View {
        View::of(&self.model)
    }
}
