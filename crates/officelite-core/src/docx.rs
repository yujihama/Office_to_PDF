//! WordprocessingML parser (placeholder, replaced by the real parser).

use crate::fonts::FontCtx;
use crate::ir::{Cmd, FontSpec, HAlign, Page, Paragraph, TextBox, A4_H, A4_W};
use crate::zip::Zip;
use crate::{EmitFn, Error, Options, ParseCtl};

pub fn convert(_zip: &Zip, ctx: &mut FontCtx, _opts: &Options, _ctl: &ParseCtl, emit: &mut EmitFn) -> Result<(), Error> {
    let mut page = Page::new(A4_W, A4_H);
    let font = FontSpec::sized(14.0);
    page.cmds.push(Cmd::TextBox(Box::new(TextBox::new(72.0, 72.0, 450.0, 200.0, vec![Paragraph::simple("docx stub: 日本語テスト、Hello World (括弧) 123。", font, HAlign::Left)]))));
    emit(ctx, page);
    Ok(())
}
