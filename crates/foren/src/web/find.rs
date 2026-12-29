//! Search the painted text, keeping enough source positions to highlight a
//! phrase across several words or lines. No search terms go to the page.

use std::collections::VecDeque;
use foren_core::layout::Item;

const MAX_MATCHES:usize=10_000;
const MAX_HIGHLIGHTS:usize=50_000;

#[derive(Clone,Copy,Debug)]
pub(crate) struct Highlight {
    pub group:usize,
    pub item_index:usize,
    pub x:f32,
    pub y:f32,
    pub w:f32,
    pub h:f32,
    pub fixed:bool,
}

#[derive(Default)]
pub(crate) struct PageMatches {
    query:String,
    pub first:Vec<usize>,
    pub highlights:Vec<Highlight>,
}

/// A streaming prefix matcher (KMP). Only the current prefix needs its source
/// positions. Lowercase expansion keeps the original character indices.
struct Matcher<P> {
    pattern:Vec<char>,
    fallback:Vec<usize>,
    matched:VecDeque<P>,
    space:bool,
}

impl<P:Copy> Matcher<P> {
    fn new(needle:&str) -> Self {
        let mut pattern=Vec::new();
        for ch in needle.chars().flat_map(char::to_lowercase) {
            if ch.is_whitespace() {
                if pattern.last()!=Some(&' ') {pattern.push(' ');}
            }else{pattern.push(ch);}
        }
        let mut fallback=vec![0;pattern.len()];
        for i in 1..pattern.len(){
            let mut j=fallback[i-1];
            while j>0 && pattern[i]!=pattern[j] {j=fallback[j-1];}
            if pattern[j]==pattern[i] {j+=1;}
            fallback[i]=j;
        }
        Self{pattern,fallback,matched:VecDeque::new(),space:false}
    }

    fn reset(&mut self){
        self.matched.clear();
        self.space=false;
    }

    fn push(&mut self,mut ch:char,origin:P)->bool {
        if self.pattern.is_empty(){return false;}
        if self.matched.len()==self.pattern.len(){self.matched.clear();}
        if ch.is_whitespace() {
            if self.space{return false;}
            ch=' ';
        }
        self.space=ch==' ';
        for lower in ch.to_lowercase(){
            let mut n=self.matched.len();
            while n>0 && self.pattern[n]!=lower {n=self.fallback[n-1];}
            while self.matched.len()>n {self.matched.pop_front();}
            if self.pattern[n]==lower {
                self.matched.push_back(origin);
                if self.matched.len()==self.pattern.len(){return true;}
            }
        }
        false
    }
}

#[cfg(test)]
pub(crate) fn find_substring_ranges(haystack:&str,needle:&str)->Vec<(usize,usize)> {
    let mut matcher=Matcher::new(needle);
    let mut hits=Vec::new();
    for (i,ch) in haystack.chars().enumerate(){
        if matcher.push(ch,i){
            let start=matcher.matched[0];
            hits.push((start,i+1-start));
        }
    }
    hits
}

#[derive(Clone,Copy)]
struct Position {
    item:usize,
    index:usize,
    total:usize,
}

#[derive(Clone,Copy)]
struct Run {
    right:f32,
    y:f32,
    size:f32,
    editor:Option<u32>,
}

impl PageMatches {
    /// Called only when the query changes or a new layout replaces this cache.
    pub fn update(&mut self,items:&[Item],query:&str) {
        if self.query==query {return;}
        self.query.clear();
        self.query.push_str(query);
        self.first.clear();
        self.highlights.clear();
        if query.is_empty(){return;}
        let mut matcher = Matcher::new(query);
        let mut fixed_depth=0usize;
        let mut previous:Option<Run>=None;
        for (item_index,item) in items.iter().enumerate(){
            match item {
                Item::PushFixed=>fixed_depth+=1,
                Item::PopFixed=>fixed_depth=fixed_depth.saturating_sub(1),
                Item::Text{x,y,width,size,text,editor_node_id,..} if !text.is_empty()
                    && x.is_finite() && y.is_finite() && width.is_finite() && *width>=0.0 && size.is_finite()=>{
                    let fixed=fixed_depth>0;
                    if let Some(prev)=previous {
                        let em=size.max(prev.size).max(1.0);
                        let dy=y-prev.y;
                        let dx=x-prev.right;
                        let same_line=dy.abs()<=em*0.5;
                        // Text items omit the intervening space. Adjacent spans
                        // can split a word. Avoid joining unrelated columns,
                        // widely separated paragraphs and different editors.
                        if prev.editor!=*editor_node_id || dy < -em*0.5 || dy > em*1.85 ||
                            dx>em*2.5 || (same_line && dx < -em*0.5) {
                            matcher.reset();
                        } else if (!same_line || dx>0.5) && matcher.push(' ',None)
                            && !self.add_match(items,&matcher.matched,fixed) {return;}
                    }
                    previous=Some(Run{right:x+width,y:*y,size:*size,editor:*editor_node_id});
                    let total=text.chars().count();
                    for (index,ch) in text.chars().enumerate(){
                        let position=Position{item:item_index,index,total};
                        if matcher.push(ch,Some(position)) && !self.add_match(items,&matcher.matched,fixed){return;}
                    }
                    continue;
                }
                Item::Rect{..}|Item::GradientRect{..}|Item::BoxShadow{..}=>continue,
                _=>{}
            }
            previous=None;
            matcher.reset();
        }
    }

    fn add_match(&mut self,items:&[Item],matched:&VecDeque<Option<Position>>,fixed:bool)->bool {
        let first=self.highlights.len();
        let mut positions=matched.iter().flatten().copied().peekable();
        while let Some(start)=positions.next() {
            let mut end=start.index;
            while let Some(next)=positions.next_if(|p|p.item==start.item){end=next.index;}
            let Item::Text{x,y,width,size,..}=&items[start.item] else {continue};
            if let Some((x,y,w,h))=match_rect_in_text(*x,*y,*width,*size,start.total,start.index,end-start.index+1) {
                // Each clip or fixed-position boundary resets the matcher.
                // Coalesce nearby pieces of this match on one baseline so
                // the spaces between words share a continuous highlight.
                if let Some(line)=self.highlights.get_mut(first..).and_then(|s|s.last_mut()) {
                    let gap=x-(line.x+line.w);
                    let height=h.min(line.h);
                    if (line.y-y).abs() <= height*0.25 && gap>=-height*0.25 && gap<=height*0.85 {
                        let bottom=(line.y+line.h).max(y+h);
                        line.y=line.y.min(y);
                        line.h=bottom-line.y;
                        line.w=line.w.max(x+w-line.x);
                        continue;
                    }
                }
                if self.highlights.len()>=MAX_HIGHLIGHTS {
                    self.highlights.truncate(first);
                    return false;
                }
                self.highlights.push(Highlight{group:self.first.len(),item_index:start.item,x,y,w,h,fixed});
            }
        }
        if self.highlights.len()>first {self.first.push(first);}
        self.first.len()<MAX_MATCHES && self.highlights.len()<MAX_HIGHLIGHTS
    }
}

/// Approximate a match rectangle within one laid-out text item, returning
/// `(x, y, w, h)` in the item's coordinate space (document or fixed viewport).
pub(crate) fn match_rect_in_text(
    item_x: f32,
    item_y: f32,
    item_width: f32,
    item_size: f32,
    total_chars: usize,
    start_char: usize,
    match_chars: usize,
) -> Option<(f32, f32, f32, f32)> {
    if total_chars == 0
        || match_chars == 0
        || start_char >= total_chars
        || !item_x.is_finite()
        || !item_y.is_finite()
        || !item_width.is_finite()
        || item_width < 0.0
        || !item_size.is_finite()
    {
        return None;
    }
    let total = total_chars as f32;
    let start_frac = start_char as f32 / total;
    let count = match_chars.min(total_chars - start_char) as f32;
    let x = item_x + item_width * start_frac;
    let w = (item_width * count / total).max(4.0);
    let h = (item_size * 1.25).max(10.0);
    if !x.is_finite() || !w.is_finite() || !h.is_finite() {
        return None;
    }
    Some((x, item_y, w, h))
}

