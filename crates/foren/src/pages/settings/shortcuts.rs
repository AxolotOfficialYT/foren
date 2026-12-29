//! Searchable reference for browser and in-page keyboard actions.
use eframe::egui::{self,vec2,Align,Align2,CornerRadius,Frame,Key,Margin,Modifiers,Rect,RichText,Sense,Stroke,StrokeKind,Ui,Vec2};
use crate::icons::{self, Icon};
use crate::theme::{with_alpha, Palette};
use crate::widgets;

pub(super) struct Group {
    title: &'static str,
    icon: Icon,
    pub rows: &'static [(&'static str,&'static str)],
}

pub(super) const GROUPS: &[Group] = &[
    Group {title:"On the page", icon:Icon::Keyboard, rows:&[
        ("Next link or control", "Tab"),
        ("Previous link or control", "Shift + Tab"),
        ("Follow a link", "Enter"),
        ("Expand or collapse a section", "Enter / Space"),
        ("Toggle a checkbox", "Space"),
        ("Scroll one screen", "Page Down / Page Up"),
        ("Top or bottom of page", "Home / End"),
    ]},
    Group {title:"Tabs and navigation",icon:Icon::Globe,rows:&[
        ("New tab","Ctrl + T"),
        ("Close tab","Ctrl + W"),
        ("Reopen closed tab","Ctrl + Shift + T"),
        ("Next tab","Ctrl + Tab"),
        ("Previous tab","Ctrl + Shift + Tab"),
        ("Focus address bar", "Ctrl + L"),
        ("Copy page address", "Ctrl + Shift + C"),
        ("Search from the start page", "Ctrl + K"),
        ("Reload page", "Ctrl + R / F5"),
        ("Stop loading", "Esc"),
        ("Go back", "Alt + Left"),
        ("Go forward", "Alt + Right"),
    ]},
    Group {title:"Find and view",icon:Icon::Search,rows:&[
        ("Find in page", "Ctrl + F"),
        ("Next match", "F3 / Ctrl + G"),
        ("Previous match", "Shift + F3 / Ctrl + Shift + G"),
        ("Close Find", "Esc"),
        ("Zoom in", "Ctrl + +"),
        ("Zoom out", "Ctrl + -"),
        ("Reset zoom", "Ctrl + 0"),
        ("Full screen", "F11 / Ctrl + Shift + F"),
    ]},
    Group {title:"Library and settings",icon:Icon::Bookmark,rows:&[
        ("Bookmark this page", "Ctrl + D"),
        ("Bookmarks", "Ctrl + B"),
        ("History", "Ctrl + H"),
        ("Open settings", "Ctrl + ,"),
        ("About Foren", "F1"),
    ]},
];

// "Ctrl+Shift+T" and "ctrl shift t" should find the same key combination.
// Single-letter keys must not match the first letter of an unrelated word.
fn matches_query(label:&str,keys:&str,query:&str) -> bool {
    let query=query.trim();
    if query.is_empty() {return true;}
    let label=label.to_lowercase();
    let keys=keys.to_lowercase();
    let compact=|s:&str| s.split_whitespace().collect::<String>();
    if query == "+" {return keys.split(" / ").any(|chord|chord.ends_with(" + +"));}
    if query.contains('+') {
        let wanted = compact(query);
        return keys.split(" / ").any(|chord| {
            let chord = compact(chord);
            chord == wanted || chord.strip_prefix(&wanted).is_some_and(|rest| rest.starts_with('+'))
        });
    }
    query.split_whitespace().all(|word|{
        if word.chars().count()>1 && label.contains(word) {return true;}
        keys.split_whitespace().any(|key|key==word)
    })
}

pub(super) fn show(ui:&mut Ui,p:&Palette) {
    let id=ui.make_persistent_id("shortcut_search");
    let mut query=ui.data(|d| d.get_temp::<String>(id)).unwrap_or_default();
    let find=ui.input_mut(|input|input.consume_key(Modifiers::CTRL,Key::F));
    if find {
        ui.memory_mut(|m|m.request_focus(id));
        ui.scroll_to_cursor(Some(Align::TOP));
    }
    // egui releases focus at the start of an Escape frame.
    if ui.memory(|m|m.has_focus(id) || m.had_focus_last_frame(id))
        && ui.input_mut(|i|i.consume_key(Modifiers::NONE,Key::Escape))
    {
        if query.is_empty() {
            ui.memory_mut(|m|m.surrender_focus(id));
        } else {
            query.clear();
            ui.memory_mut(|m|m.request_focus(id));
        }
    }
    ui.label(RichText::new("Keyboard shortcuts").size(widgets::scale_size(24.0)).color(p.text));
    ui.add_space(6.0);
    let response=Frame::new().fill(p.surface).stroke(Stroke::new(1.0,p.border))
        .corner_radius(CornerRadius::same(10)).inner_margin(Margin::symmetric(10,4))
        .show(ui,|ui|{
            ui.set_width(ui.available_width());
            ui.horizontal(|ui|{
                ui.set_height(32.0);
                let (icon,_) = ui.allocate_exact_size(Vec2::splat(18.0),Sense::hover());
                icons::draw(ui.painter(),Icon::Search,icon,p.muted);
                let width=(ui.available_width()-42.0).max(90.0);
                let response=ui.add(egui::TextEdit::singleline(&mut query)
                    .id(id).hint_text(RichText::new("Search actions or keys").color(p.muted))
                    .char_limit(96).font(widgets::font(14.0)).text_color(p.text)
                    .frame(Frame::NONE).desired_width(width));
                if query.is_empty() {
                    ui.allocate_space(vec2(32.0,32.0));
                }else if widgets::icon_button(ui,Icon::Close,true,"Clear search",p).clicked(){
                    query.clear();
                    response.request_focus();
                }
                response.has_focus()
            }).inner
        });
    if response.inner {
        ui.painter().rect_stroke(response.response.rect,10.0,Stroke::new(1.5,p.accent),StrokeKind::Inside);
    }
    let filter=query.trim().to_lowercase();
    ui.data_mut(|d|d.insert_temp(id,query));
    let mut any=false;
    for group in GROUPS {
        let rows: Vec<_>=group.rows.iter().filter(|(label,keys)|matches_query(label,keys,&filter)).collect();
        if rows.is_empty(){continue;}
        any=true;
        ui.add_space(13.0);
        ui.horizontal(|ui|{
            let (icon,_) = ui.allocate_exact_size(Vec2::splat(17.0),Sense::hover());
            icons::draw(ui.painter(),group.icon,icon,p.accent);
            ui.label(RichText::new(group.title).size(widgets::scale_size(15.0)).strong().color(p.text));
        });
        ui.add_space(1.0);
        widgets::card_frame(p).inner_margin(Margin::symmetric(16,6)).show(ui,|ui|{
            ui.spacing_mut().item_spacing.y=0.0;
            for (index,(label,keys)) in rows.into_iter().enumerate(){
                if index>0 {widgets::chevron_divider(ui,p);}
                shortcut_row(ui,label,keys,p);
            }
        });
    }
    if !any {
        ui.add_space(18.0);
        ui.label(RichText::new("No matching shortcuts").color(p.text).size(widgets::scale_size(16.0)));
        ui.label(RichText::new("Try a key like Tab or an action like zoom.").color(p.muted).size(widgets::scale_size(13.0)));
    }
}

fn shortcut_row(ui:&mut Ui,label:&str,keys:&str,p:&Palette) {
    let width=ui.available_width();
    let title=ui.painter().layout_no_wrap(label.to_owned(),widgets::font(14.0),p.text);
    let key_font=widgets::mono(12.0);
    let parts:Vec<_>=keys.split(" / ").map(|chord|{
        chord.split(" + ").map(|key|{
            let text = ui.painter().layout_no_wrap(key.to_owned(),key_font.clone(),p.text);
            let size = (text.size().x + 14.0).max(24.0);
            (text,size)
        }).collect::<Vec<_>>()
    }).collect();
    let badge_h=(key_font.size+11.0).max(24.0);
    let chord_width=|keys:&Vec<(_,f32)>|keys.iter().map(|(_,w)|w).sum::<f32>() + (keys.len()-1) as f32 * 15.0;
    let key_width = parts.iter().map(chord_width).sum::<f32>()+(parts.len()-1) as f32 * 28.0;
    let stacked = title.size().x+key_width+20.0>width;
    let split=key_width>width;
    if stacked {
        ui.add_space(10.0);
        ui.label(RichText::new(label).font(widgets::font(14.0)).color(p.text));
    }
    let keys_h=if split { (parts.len() as f32)*(badge_h+6.0)-6.0 } else {badge_h};
    let height = keys_h+16.0;
    let (row,response)=ui.allocate_exact_size(vec2(width,height),Sense::hover());
    if response.hovered() {
        ui.painter().rect_filled(row.expand2(vec2(8.0,0.0)),6.0,with_alpha(p.accent,13));
    }
    if !stacked {
        ui.painter().galley(row.left_center()-vec2(0.0,title.size().y*0.5),title,p.text);
    }
    let mut x=if stacked {row.left()}else{row.right()-key_width};
    let mut y=row.top()+8.0+badge_h*0.5;
    for (i,chord) in parts.iter().enumerate(){
        if i>0 {
            if split {x=row.left();y+=badge_h+6.0;}else{
                ui.painter().text(egui::pos2(x+14.0,y),Align2::CENTER_CENTER,"or",widgets::font(12.0),p.muted);
                x+=28.0;
            }
        }
        for (k,(text,w)) in chord.iter().enumerate(){
            if k>0 {
                ui.painter().text(egui::pos2(x+7.5,y),Align2::CENTER_CENTER,"+",widgets::font(12.0),p.muted);
                x+=15.0;
            }
            let rect=Rect::from_center_size(egui::pos2(x+w*0.5,y),vec2(*w,badge_h));
            ui.painter().rect_filled(rect,5.0,p.surface_alt);
            ui.painter().rect_stroke(rect,5.0,Stroke::new(1.0,p.border),StrokeKind::Inside);
            ui.painter().galley(rect.center()-text.size()*0.5,text.clone(),p.text);
            x+=w;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(query:&str)->Vec<&'static str>{
        let filter=query.to_lowercase();
        GROUPS.iter().flat_map(|group|group.rows).filter_map(|(label,keys)|{
            matches_query(label,keys,&filter).then_some(*label)
        }).collect()
    }

    #[test]
    fn search_separates_single_keys_and_matches_compact_chords() {
        assert_eq!(search("  CTRL+T  "),["New tab"]);
        assert_eq!(search("ctrl + Tab"),["Next tab"]);
        assert_eq!(search("ctrl shift t"),["Reopen closed tab"]);
        assert_eq!(search("Ctrl+Shift+G"), ["Previous match"]);
        assert_eq!(search("ctrl++"), ["Zoom in"]);
        assert_eq!(search("+"), ["Zoom in"]);
        assert_eq!(search("shift control"), ["Previous link or control"]);
        assert_eq!(search("space"),["Expand or collapse a section","Toggle a checkbox"]);
        assert_eq!(search("ZOOM"),["Zoom in","Zoom out","Reset zoom"]);
        assert!(search("no such action").is_empty());
        assert_eq!(search("").len(), GROUPS.iter().map(|g|g.rows.len()).sum::<usize>());
    }

    #[test]
    fn keyboard_filter_handles_escape_and_clears_an_empty_result(){
        let ctx=egui::Context::default();
        crate::theme::install_fonts(&ctx);
        let frame=|events:Vec<egui::Event>| {
            let input=egui::RawInput{
                screen_rect:Some(Rect::from_min_size(egui::Pos2::ZERO,vec2(440.0,650.0))),
                events,..Default::default()
            };
            let output=ctx.run_ui(input,|ui|show(ui,&crate::theme::THEMES[0].palette));
            let words:Vec<String>=output.shapes.iter().filter_map(|part|match &part.shape{
                egui::Shape::Text(text)=>Some(text.galley.text().to_owned()),_=>None,
            }).collect();
            output.drop_without_applying_deltas();
            words
        };
        let key = |key,modifiers| [true,false].into_iter().map(|pressed|egui::Event::Key{
            key,physical_key:Some(key),pressed,repeat:false,modifiers
        }).collect::<Vec<_>>();
        frame(vec![]);
        frame(key(Key::F,Modifiers::CTRL));
        let words=frame(vec![egui::Event::Text("Ctrl+T".into())]);
        assert!(words.iter().any(|w|w=="New tab"));
        assert!(!words.iter().any(|w|w=="Next tab"));
        let words=frame(vec![egui::Event::Text("xyz".into())]);
        assert!(words.iter().any(|w|w=="No matching shortcuts"));
        frame(key(Key::Escape,Modifiers::NONE));
        let words=frame(vec![]);
        assert!(words.iter().any(|w|w=="Next link or control"));
        assert!(words.iter().all(|w|!w.contains("xyz")));
    }
}
