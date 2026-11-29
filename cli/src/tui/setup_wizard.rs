use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph, Wrap},
    Frame,
};

use crate::local::setup::ProjectDetection;

use super::list_nav::ListNav;
use super::App;

#[derive(Default)]
pub struct SetupWizardWidget {
    pub nav: ListNav<ProjectDetection>,
    pub cwd: String,
}

impl SetupWizardWidget {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_items(&mut self, items: Vec<ProjectDetection>, cwd: String) {
        self.nav.set_items(items);
        self.cwd = cwd;
    }
}

pub fn render(f: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(f.area());

    let main_area = chunks[0];
    let footer_area = chunks[1];

    if app.setup_wizard.nav.items.is_empty() {
        let msg = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "No known project manifest files found in:",
                Style::default().fg(Color::Yellow),
            )),
            Line::from(Span::styled(
                app.setup_wizard.cwd.as_str(),
                Style::default().fg(Color::Cyan),
            )),
            Line::from(""),
            Line::from("Supported: Cargo.toml, go.mod, package.json, pyproject.toml,"),
            Line::from("           pom.xml, composer.json, *.gemspec, *.nuspec, *.csproj,"),
            Line::from("           *.tf, environment.yml"),
        ])
        .block(
            Block::default()
                .title(format!(" Setup Wizard — {} ", app.setup_wizard.cwd))
                .borders(Borders::ALL),
        );
        f.render_widget(msg, main_area);
    } else {
        let h_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(28), Constraint::Min(0)])
            .split(main_area);

        let list_area = h_chunks[0];
        let detail_area = h_chunks[1];

        // Left: project list
        let items: Vec<ListItem> = app
            .setup_wizard
            .nav
            .items
            .iter()
            .map(|d| {
                let base = if let Some(ref name) = d.package_name {
                    format!("{} ({})", d.registry_type, name)
                } else {
                    d.registry_type.to_string()
                };
                let label = if d.relative_path.is_empty() {
                    base
                } else {
                    format!("{base} [{}]", d.relative_path)
                };
                ListItem::new(Line::from(Span::styled(
                    label,
                    Style::default().fg(Color::White),
                )))
            })
            .collect();

        let list = List::new(items)
            .block(Block::default().title(" Detected ").borders(Borders::ALL))
            .highlight_style(
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");

        f.render_stateful_widget(list, list_area, &mut app.setup_wizard.nav.state.clone());

        // Right: instructions for selected project
        let detail_text = if let Some(det) = app.setup_wizard.nav.selected() {
            let lines: Vec<Line> = det
                .instructions
                .lines()
                .map(|l| Line::from(Span::raw(l)))
                .collect();
            lines
        } else {
            vec![Line::from(Span::styled(
                "Select a project on the left",
                Style::default().fg(Color::DarkGray),
            ))]
        };

        let detail = Paragraph::new(detail_text)
            .block(
                Block::default()
                    .title(" Setup instructions ")
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false });
        f.render_widget(detail, detail_area);
    }

    let footer = Paragraph::new(" ↑↓: select  Esc: back  ?: help")
        .style(Style::default().fg(Color::DarkGray));
    f.render_widget(footer, footer_area);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detection(registry_type: &'static str, name: Option<&str>) -> ProjectDetection {
        ProjectDetection {
            registry_type,
            package_name: name.map(|s| s.to_owned()),
            instructions: format!("setup {registry_type}"),
            relative_path: String::new(),
            base_url: "http://localhost:8080/proxy/<registry>".to_owned(),
            registry_name: None,
        }
    }

    #[test]
    fn set_items_selects_first_and_stores_cwd() {
        let mut w = SetupWizardWidget::new();
        w.set_items(
            vec![detection("npm", Some("left-pad")), detection("cargo", None)],
            "/home/user/project".to_owned(),
        );
        assert_eq!(w.nav.state.selected(), Some(0));
        assert_eq!(w.cwd, "/home/user/project");
        assert_eq!(w.nav.selected().unwrap().registry_type, "npm");
    }

    #[test]
    fn set_items_empty_leaves_selection_unset() {
        let mut w = SetupWizardWidget::new();
        w.set_items(vec![], "/tmp".to_owned());
        assert_eq!(w.nav.state.selected(), None);
        assert!(w.nav.selected().is_none());
    }

    #[test]
    fn next_and_prev_wrap_around() {
        let mut w = SetupWizardWidget::new();
        w.set_items(
            vec![
                detection("npm", None),
                detection("cargo", None),
                detection("maven", None),
            ],
            "/tmp".to_owned(),
        );

        w.nav.next();
        assert_eq!(w.nav.state.selected(), Some(1));
        w.nav.next();
        assert_eq!(w.nav.state.selected(), Some(2));
        w.nav.next();
        assert_eq!(w.nav.state.selected(), Some(0));

        w.nav.prev();
        assert_eq!(w.nav.state.selected(), Some(2));
    }

    #[test]
    fn next_and_prev_on_empty_list_are_noops() {
        let mut w = SetupWizardWidget::new();
        w.nav.next();
        w.nav.prev();
        assert_eq!(w.nav.state.selected(), None);
    }
}
