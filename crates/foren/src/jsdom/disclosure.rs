use super::{Dom, DomKind, NodeId};
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Disclosures {
    pub has_groups: bool,
    queue: Vec<(NodeId, bool)>,
    pending: HashSet<NodeId>,
}

impl Dom {
    pub(super) fn queue_toggle(&mut self, id: NodeId, was_open: bool) {
        if self.disclosures.pending.insert(id) {
            self.disclosures.queue.push((id, was_open));
        }
    }

    /// Keep the first old state and the last new state of each element in a task.
    pub fn take_toggles(&mut self) -> Vec<(NodeId, bool, bool)> {
        self.disclosures.pending.clear();
        std::mem::take(&mut self.disclosures.queue).into_iter()
            .map(|(id, old)| (id, old, self.get_attr(id, "open").is_some())).collect()
    }

    fn group(&self, id: NodeId) -> Option<&str> {
        let DomKind::Element { tag, attrs } = &self.nodes.get(id)?.kind else {return None};
        if tag != "details" || !attrs.iter().any(|(k,_)| k=="open") {return None;}
        attrs.iter().find(|(k,v)| k=="name" && !v.is_empty()).map(|(_,v)|v.as_str())
    }

    /// Opening a grouped section closes its peers. Inserting a section or
    /// changing its name preserves the existing open member of that tree.
    pub(super) fn reconcile_group(&mut self, id: NodeId, opened: bool) {
        let Some(group) = self.group(id).map(str::to_owned) else { return };
        self.disclosures.has_groups = true;
        let mut root = id;
        while let Some(parent) = self.parent(root) {root = parent;}
        let mut stack = vec![root];
        while let Some(current) = stack.pop() {
            if current != id && self.group(current) == Some(group.as_str()) {
                if !opened {
                    self.remove_attr(id, "open");
                    return;
                }
                self.remove_attr(current, "open");
            }
            stack.extend(self.nodes[current].children.iter().copied());
        }
    }

    pub(super) fn reconcile_added_disclosures(&mut self, roots: &[NodeId]) {
        let mut stack = roots.to_vec();
        while let Some(id) = stack.pop() {
            if self.group(id).is_some() {self.reconcile_group(id, false);}
            if let Some(node) = self.nodes.get(id) {
                stack.extend(node.children.iter().copied());
            }
        }
    }

    /// A link into the body of a disclosure reveals its ancestors. Targeting
    /// the visible summary (or a link inside it) leaves that disclosure alone.
    pub fn set_fragment(&mut self, hash: Option<&str>) -> bool {
        self.interaction.target = None;
        let Some(hash) = hash.filter(|h| !h.is_empty()) else {return false};
        let name = foren_core::url::percent_decode_lossy(hash);
        let target = self.get_element_by_id(&name).or_else(|| {
            self.find_descendant(self.root, &|node| matches!(&node.kind,
                DomKind::Element {tag,attrs} if tag=="a" && attrs.iter().any(|(k,v)| k=="name" && *v==name)))
        });
        self.interaction.target = target;
        let Some(mut child) = target else {return false};
        let mut revealed = false;
        while let Some(parent) = self.parent(child) {
            if self.tag_name(parent) == "details" && self.get_attr(parent, "open").is_none() {
                let summary = self.nodes[parent].children.iter().find(|&&id| self.tag_name(id) == "summary");
                if summary != Some(&child) {
                    self.set_attr(parent, "open", "");
                    revealed = true;
                }
            }
            child = parent;
        }
        revealed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouping_handles_parsing_reparenting_renaming_and_empty_names() {
        let mut dom=Dom::from_html(r#"<details name=x open></details>
           <section><details name=x open></details></section>
           <details open name=""></details><details name="" open></details>"#);
        let ids=dom.query_selector_all(0,"details");
        assert_eq!(dom.query_selector_all(0,"details:open"),[ids[0],ids[2],ids[3]]);
        let group = dom.create_element("details");
        dom.set_attr(group,"open","");
        dom.set_attr(group,"name","x");
        assert!(dom.matches(group,":open"));
        dom.insert_before(0,group,Some(ids[0]));
        assert!(!dom.matches(group,":open"));
        dom.set_attr(ids[2],"name","x");
        assert!(!dom.matches(ids[2],":open"));
        dom.set_attr(ids[1],"OPEN","true");
        assert!(!dom.matches(ids[0],":open"));
        assert!(dom.matches(ids[1],":open"));
        assert!(dom.matches(ids[3],":open"));
        dom.set_inner_html(ids[3],"<details open name=x></details>");
        assert_eq!(dom.query_selector_all(0,"details[name=x]:open"),[ids[1]]);
    }

    #[test]
    fn toggles_are_coalesced_independently_of_mutation_observers() {
        let mut dom=Dom::from_html("<details name=x open></details><details name=x></details>");
        let ids=dom.query_selector_all(0,"details");
        dom.set_attr(ids[1],"open","");
        dom.set_attr(ids[1],"open","false");
        dom.remove_attr(ids[1],"open");
        assert_eq!(dom.take_mutations().len(),4);
        assert_eq!(dom.take_toggles(),[(ids[1],false,false),(ids[0],true,false)]);
        assert!(dom.take_toggles().is_empty());
    }

    #[test]
    fn links_to_summaries_do_not_open_their_own_section() {
        let mut dom=Dom::from_html("<details><summary>Outer</summary>
          <details><summary><span id='café'>Inner</span></summary>Body</details></details>");
        let outer=dom.query_selector(0,"details").unwrap();
        dom.set_fragment(Some("caf%C3%A9"));
        assert_eq!(dom.query_selector_all(0,":open"),[outer]);
        assert_eq!(dom.query_selector(0,":target"),dom.get_element_by_id("café"));
        dom.set_fragment(None);
        assert_eq!(dom.query_selector(0,":target"),None);
        assert!(dom.matches(outer,":open"));
    }
}
