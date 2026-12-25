//! Paleta de comandos Glass (`Ctrl+P`) y catálogo compartido de comandos `/`
//! del composer. Todo comando se ejecuta contra el estado real (`AppView`).

use gpui::{
    AnyElement, ClickEvent, Context, IntoElement, ParentElement, SharedString, Styled, Window, div,
    prelude::*, px,
};
use gpui_component::input::Input;

use crate::app::AppView;
use crate::custom_commands::CustomCommand;
use crate::skills::{SkillMeta, SkillSource};
use crate::theme;
use crate::ui::icons::{self, IconName};
use crate::ui::{glass_modal, key_chip, specular_highlight};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteCommand {
    NewSession,
    ToggleAgentMode,
    ChangeModel,
    Compact,
    VerifyBlood,
    MapRepo,
    Inspector,
    Settings,
}

impl PaletteCommand {
    pub const ALL: [PaletteCommand; 8] = [
        PaletteCommand::NewSession,
        PaletteCommand::ToggleAgentMode,
        PaletteCommand::ChangeModel,
        PaletteCommand::Compact,
        PaletteCommand::VerifyBlood,
        PaletteCommand::MapRepo,
        PaletteCommand::Inspector,
        PaletteCommand::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PaletteCommand::NewSession => "Nueva sesión",
            PaletteCommand::ToggleAgentMode => "Alternar modo PLAN / BUILD",
            PaletteCommand::ChangeModel => "Cambiar modelo",
            PaletteCommand::Compact => "Compactar contexto",
            PaletteCommand::VerifyBlood => "Ejecutar verificación Blood",
            PaletteCommand::MapRepo => "Mapear repositorio",
            PaletteCommand::Inspector => "Abrir Inspector",
            PaletteCommand::Settings => "Abrir Ajustes",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            PaletteCommand::NewSession => "Ctrl+T",
            PaletteCommand::ToggleAgentMode => "Tab",
            PaletteCommand::ChangeModel => "Modelo",
            PaletteCommand::Compact => "Ctrl+O",
            PaletteCommand::VerifyBlood => "blood_verify",
            PaletteCommand::MapRepo => "blood_map",
            PaletteCommand::Inspector => "Ctrl+E",
            PaletteCommand::Settings => "Ctrl+,",
        }
    }

    pub fn keywords(self) -> &'static str {
        match self {
            PaletteCommand::NewSession => "nueva sesion tab pestaña new session",
            PaletteCommand::ToggleAgentMode => {
                "alternar modo plan build tab agente autonomia read only"
            }
            PaletteCommand::ChangeModel => "cambiar modelo model selector proveedor",
            PaletteCommand::Compact => "compactar contexto compact resumen tokens",
            PaletteCommand::VerifyBlood => {
                "ejecutar verificacion blood verificacion blood_verify check test compilar"
            }
            PaletteCommand::MapRepo => "mapear repositorio mapa blood_map map estructura",
            PaletteCommand::Inspector => "abrir inspector archivos diff ctrl+e",
            PaletteCommand::Settings => "abrir ajustes configuracion settings ctrl+,",
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            PaletteCommand::NewSession => IconName::Plus,
            PaletteCommand::ToggleAgentMode => IconName::ListPlan,
            PaletteCommand::ChangeModel => IconName::Bot,
            PaletteCommand::Compact => IconName::ListPlan,
            PaletteCommand::VerifyBlood => IconName::ShieldCheck,
            PaletteCommand::MapRepo => IconName::Layers,
            PaletteCommand::Inspector => IconName::Inspector,
            PaletteCommand::Settings => IconName::Settings,
        }
    }

    /// Prompt que se envía al motor para los comandos que ejecutan una tool Blood.
    ///
    /// `VerifyBlood` escribe/ejecuta y queda vetado en modo PLAN (`None`); el
    /// llamador puede mostrar un aviso para cambiar a BUILD. `MapRepo` solo lee
    /// con `blood_map`, así que funciona igual en PLAN y BUILD.
    pub fn prompt(self, plan: bool) -> Option<&'static str> {
        match self {
            PaletteCommand::VerifyBlood => {
                if plan {
                    None
                } else {
                    Some(
                        "Ejecuta blood_verify para verificar el proyecto (build/tests) y explícame el resultado y cómo corregir cualquier fallo.",
                    )
                }
            }
            PaletteCommand::MapRepo => Some(
                "Mapea la arquitectura del repositorio con blood_map y resume módulos, símbolos y puntos clave.",
            ),
            _ => None,
        }
    }
}

/// Filtra el catálogo de comandos por consulta (case-insensitive, todos los términos).
pub fn filtered_commands(query: &str) -> Vec<PaletteCommand> {
    let q = query.trim().trim_start_matches('/').to_ascii_lowercase();
    PaletteCommand::ALL
        .into_iter()
        .filter(|cmd| {
            if q.is_empty() {
                return true;
            }
            let hay = format!(
                "{} {} {}",
                cmd.label().to_ascii_lowercase(),
                cmd.keywords(),
                cmd.hint().to_ascii_lowercase()
            );
            q.split_whitespace().all(|term| hay.contains(term))
        })
        .collect()
}

/// Acción que ejecuta una entrada del menú `/` del composer: un comando
/// integrado del catálogo, un comando personalizado de `.kitsune/commands`
/// o una skill invocable con `/skill <nombre>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlashAction {
    Builtin(PaletteCommand),
    /// Nombre del comando personalizado sin `/`.
    Custom(String),
    /// Nombre de la skill (se invoca con `/skill <nombre>`).
    Skill(String),
    /// Atajo `/skills`: lista las skills disponibles sin enviar nada al motor.
    SkillList,
}

/// Entrada ya resuelta para la lista `/`: etiqueta, descripción, pista de uso
/// e icono, lista para renderizar sin volver a consultar el catálogo.
#[derive(Clone, Debug)]
pub struct SlashEntry {
    pub action: SlashAction,
    pub label: String,
    pub description: String,
    pub hint: String,
    pub icon: IconName,
}

/// Construye la lista `/` combinando los comandos integrados (primero), los
/// comandos personalizados del usuario y las skills disponibles (al final).
/// Los integrados se filtran con [`filtered_commands`]; los personalizados
/// exigen que todos los términos de `query` aparezcan en `nombre + descripción`
/// (sin distinguir mayúsculas) y se ordenan alfabéticamente por nombre. Si un
/// comando personalizado colisiona con la etiqueta de un integrado, gana el
/// integrado y no se duplica.
///
/// Las skills bloqueantes (sin nombre/descripción utilizables o con frontmatter
/// sin cerrar) se omiten. `query` vacío o `"skill"` muestran todas;
/// `"skill <términos>"` filtra por el resto de términos sobre
/// `nombre + descripción + cuándo usarla`; `"skills"` o `"skill list"` devuelven
/// solo la entrada [`SlashAction::SkillList`] (`/skills`).
pub fn filtered_slash_entries(
    query: &str,
    custom: &[CustomCommand],
    skills: &[(SkillMeta, String)],
) -> Vec<SlashEntry> {
    let q = query.trim().trim_start_matches('/').to_ascii_lowercase();
    // Atajo `/skills` (o `/skill list`): una única entrada que lista las skills
    // en vez de autocompletar la primera skill del catálogo.
    if q == "skills" || q == "skill list" {
        return vec![SlashEntry {
            action: SlashAction::SkillList,
            label: "/skills".to_string(),
            description: "Listar skills disponibles".to_string(),
            hint: "skills · listar".to_string(),
            icon: IconName::Sparkles,
        }];
    }
    let terms: Vec<&str> = q.split_whitespace().collect();

    let mut entries: Vec<SlashEntry> = filtered_commands(query)
        .into_iter()
        .map(|cmd| SlashEntry {
            action: SlashAction::Builtin(cmd),
            label: cmd.label().to_string(),
            description: cmd.hint().to_string(),
            hint: cmd.hint().to_string(),
            icon: cmd.icon(),
        })
        .collect();

    let mut customs: Vec<&CustomCommand> = custom
        .iter()
        .filter(|command| {
            let name = command.name.trim().trim_start_matches('/');
            if name.is_empty() {
                return false;
            }
            // El integrado gana: no se duplica una entrada con la misma etiqueta.
            if PaletteCommand::ALL
                .iter()
                .any(|cmd| cmd.label().eq_ignore_ascii_case(name))
            {
                return false;
            }
            if terms.is_empty() {
                return true;
            }
            let hay = format!("{} {}", name, command.description).to_ascii_lowercase();
            terms.iter().all(|term| hay.contains(*term))
        })
        .collect();
    customs.sort_by(|a, b| {
        a.name
            .trim()
            .trim_start_matches('/')
            .cmp(b.name.trim().trim_start_matches('/'))
    });

    for command in customs {
        let name = command.name.trim().trim_start_matches('/');
        let description = command.description.trim();
        entries.push(SlashEntry {
            action: SlashAction::Custom(name.to_string()),
            label: format!("/{name}"),
            description: if description.is_empty() {
                "Comando personalizado".to_string()
            } else {
                description.to_string()
            },
            hint: format!("/{name} <args>"),
            icon: IconName::Command,
        });
    }

    // Skills: `/skills` o `/skill` (sin prefijo) muestran todas; con prefijo
    // `skill ` se filtra por el resto de términos sobre nombre, descripción y
    // cuándo usarla.
    let skills_all = q.is_empty() || q == "skill";
    let skill_q = q
        .strip_prefix("skill")
        .map(|rest| rest.trim())
        .unwrap_or(&q);
    let skill_terms: Vec<&str> = if skills_all {
        Vec::new()
    } else {
        skill_q.split_whitespace().collect()
    };
    for (meta, _) in skills {
        if meta.is_blocking() {
            continue;
        }
        let name = meta.name.trim();
        if name.is_empty() {
            continue;
        }
        if !skill_terms.is_empty() {
            let hay =
                format!("{} {} {}", name, meta.description, meta.when_to_use).to_ascii_lowercase();
            if !skill_terms.iter().all(|term| hay.contains(*term)) {
                continue;
            }
        }
        let description = meta.description.trim();
        let when = meta.when_to_use.trim();
        entries.push(SlashEntry {
            action: SlashAction::Skill(name.to_string()),
            label: format!("/skill {name}"),
            description: if description.is_empty() {
                "Skill".to_string()
            } else {
                description.to_string()
            },
            hint: if when.is_empty() {
                format!(
                    "skill · {}",
                    if meta.source == SkillSource::Project {
                        "proyecto"
                    } else {
                        "global"
                    }
                )
            } else {
                format!("skill · {when}")
            },
            icon: IconName::Sparkles,
        });
    }

    entries
}

pub fn close_palette(view: &mut AppView, window: &mut Window, cx: &mut Context<AppView>) {
    view.state.palette_open = false;
    view.state.palette_query.clear();
    view.state.palette_index = 0;
    view.focus_composer(window, cx);
    cx.notify();
}

/// Overlay modal de la paleta (`Ctrl+P`): backdrop + tarjeta glass centrada.
pub fn render(view: &mut AppView, cx: &mut Context<AppView>) -> AnyElement {
    let state = &view.state;
    let commands = filtered_commands(&state.palette_query);
    let selected = if commands.is_empty() {
        0
    } else {
        state.palette_index.min(commands.len() - 1)
    };
    let count = commands.len();

    let mut list = div()
        .id("palette-list")
        .flex()
        .flex_col()
        .gap(px(2.))
        .w_full()
        .max_h(px(340.))
        .overflow_y_scroll()
        .p(px(6.));

    if commands.is_empty() {
        list = list.child(
            div()
                .px(px(12.))
                .py(px(18.))
                .text_size(px(12.5))
                .text_color(theme::text_faint())
                .child("Sin comandos que coincidan. Prueba con «modelo», «compactar», «blood»…"),
        );
    }

    for (idx, cmd) in commands.iter().enumerate() {
        let cmd = *cmd;
        let active = idx == selected;
        let plan = view.state.agent_mode.is_plan();
        list = list.child(
            div()
                .id(SharedString::from(format!("palette-cmd-{}", idx)))
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .h(px(38.))
                .w_full()
                .px(px(10.))
                .rounded(px(9.))
                .bg(if active {
                    theme::mode_selected_row(plan)
                } else {
                    gpui::rgba(0x00000000)
                })
                .border_1()
                .border_color(if active {
                    gpui::rgba(0xFFFFFF14)
                } else {
                    gpui::rgba(0x00000000)
                })
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_row()))
                .on_click(
                    cx.listener(move |this: &mut AppView, _: &ClickEvent, window, cx| {
                        this.execute_palette_command(cmd, window, cx);
                    }),
                )
                .child(icons::icon(
                    cmd.icon(),
                    15.0,
                    if active {
                        theme::mode_accent(plan)
                    } else {
                        theme::text_muted()
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(13.))
                        .text_color(if active {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(cmd.label()),
                )
                .child(key_chip(cmd.hint())),
        );
    }

    let card = glass_modal()
        .relative()
        .occlude()
        .w(px(620.))
        .max_w(px(640.))
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(specular_highlight())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .px(px(14.))
                .h(px(50.))
                .border_b_1()
                .border_color(gpui::rgba(0xFFFFFF0D))
                .child(icons::icon(IconName::Search, 16.0, theme::text_muted()))
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&view.palette_input)
                            .appearance(false)
                            .bordered(false)
                            .w_full(),
                    ),
                )
                .child(key_chip("Ctrl+P"))
                .child(
                    div()
                        .id("palette-close")
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(px(24.))
                        .h(px(24.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover_row()))
                        .on_click(
                            cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                                close_palette(this, window, cx);
                            }),
                        )
                        .child(icons::icon(IconName::Close, 13.0, theme::text_faint())),
                ),
        )
        .child(list)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .px(px(14.))
                .h(px(32.))
                .border_t_1()
                .border_color(gpui::rgba(0xFFFFFF0A))
                .text_size(px(11.))
                .text_color(theme::text_dim())
                .child("↑↓ navegar · ↵ ejecutar · Esc cerrar")
                .child(format!(
                    "{count} comando(s) · {}",
                    if view.state.agent_mode.is_plan() {
                        "PLAN"
                    } else {
                        "BUILD"
                    }
                )),
        );

    div()
        .id("palette-backdrop")
        .key_context("KitsunePalette")
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .flex()
        .flex_col()
        .items_center()
        .pt(px(96.))
        .bg(gpui::rgba(0x00000052))
        .on_click(
            cx.listener(|this: &mut AppView, _: &ClickEvent, window, cx| {
                close_palette(this, window, cx);
            }),
        )
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paleta_filtra_por_consulta() {
        assert_eq!(filtered_commands("").len(), PaletteCommand::ALL.len());
        assert_eq!(
            filtered_commands("modelo"),
            vec![PaletteCommand::ChangeModel]
        );
        assert_eq!(filtered_commands("compact"), vec![PaletteCommand::Compact]);
        assert_eq!(
            filtered_commands("blood_verify"),
            vec![PaletteCommand::VerifyBlood]
        );
        assert_eq!(
            filtered_commands("/plan"),
            vec![PaletteCommand::ToggleAgentMode]
        );
        assert!(filtered_commands("zzz-inexistente").is_empty());
    }

    #[test]
    fn cada_comando_tiene_etiqueta_e_icono() {
        for cmd in PaletteCommand::ALL {
            assert!(!cmd.label().is_empty());
            assert!(!cmd.hint().is_empty());
            let _ = cmd.icon();
        }
    }

    #[test]
    fn prompt_blood_respeta_modo_plan() {
        // VerifyBlood ejecuta build/tests: prohibido en PLAN, permitido en BUILD.
        assert!(PaletteCommand::VerifyBlood.prompt(true).is_none());
        assert!(PaletteCommand::VerifyBlood.prompt(false).is_some());
        // MapRepo es solo lectura con blood_map: válido en ambos modos.
        assert!(PaletteCommand::MapRepo.prompt(true).is_some());
        assert!(PaletteCommand::MapRepo.prompt(false).is_some());
        // El resto de comandos no generan prompt de motor.
        for cmd in [
            PaletteCommand::NewSession,
            PaletteCommand::ToggleAgentMode,
            PaletteCommand::ChangeModel,
            PaletteCommand::Compact,
            PaletteCommand::Inspector,
            PaletteCommand::Settings,
        ] {
            assert!(cmd.prompt(true).is_none());
            assert!(cmd.prompt(false).is_none());
        }
    }

    fn custom(name: &str, description: &str) -> CustomCommand {
        CustomCommand {
            name: name.to_string(),
            description: description.to_string(),
            template: "plantilla".to_string(),
            source: format!(".kitsune/commands/{name}.md"),
        }
    }

    fn skill(
        name: &str,
        description: &str,
        when: &str,
        source: SkillSource,
    ) -> (SkillMeta, String) {
        (
            SkillMeta {
                name: name.to_string(),
                description: description.to_string(),
                when_to_use: when.to_string(),
                path: std::path::PathBuf::from(format!("skills/{name}/SKILL.md")),
                source,
                problems: Vec::new(),
            },
            format!("Cuerpo de {name}"),
        )
    }

    #[test]
    fn slash_vacio_incluye_integrados_y_personalizados() {
        let customs = vec![
            custom("revisar", "Revisa el diff actual"),
            custom("zz-resumen", ""),
        ];
        let entries = filtered_slash_entries("", &customs, &[]);
        assert_eq!(
            entries.len(),
            PaletteCommand::ALL.len() + customs.len(),
            "deben aparecer todos los integrados y los personalizados"
        );
        // Primero los integrados, en el mismo orden que el catálogo.
        for (entry, cmd) in entries.iter().zip(PaletteCommand::ALL) {
            assert_eq!(entry.action, SlashAction::Builtin(cmd));
            assert_eq!(entry.label, cmd.label());
            assert_eq!(entry.hint, cmd.hint());
        }
        // Después los personalizados, ordenados alfabéticamente por nombre.
        assert_eq!(
            entries[PaletteCommand::ALL.len()].action,
            SlashAction::Custom("revisar".into())
        );
        assert_eq!(entries[PaletteCommand::ALL.len()].label, "/revisar");
        assert_eq!(entries[PaletteCommand::ALL.len()].icon, IconName::Command);
        assert_eq!(entries[PaletteCommand::ALL.len()].hint, "/revisar <args>");
        let vacio = entries
            .last()
            .expect("entrada personalizada sin descripción");
        assert_eq!(vacio.action, SlashAction::Custom("zz-resumen".into()));
        assert_eq!(vacio.description, "Comando personalizado");
    }

    #[test]
    fn slash_filtra_por_nombre_y_descripcion() {
        let customs = vec![
            custom("revisar", "Revisa el diff actual"),
            custom("commits", "Sugiere mensajes de commit"),
        ];
        // Por nombre (con o sin slash inicial, sin distinguir mayúsculas).
        let por_nombre = filtered_slash_entries("/REVISAR", &customs, &[]);
        assert_eq!(por_nombre.len(), 1);
        assert_eq!(por_nombre[0].action, SlashAction::Custom("revisar".into()));

        // Por descripción.
        let por_desc = filtered_slash_entries("commit", &customs, &[]);
        assert_eq!(por_desc.len(), 1);
        assert_eq!(por_desc[0].label, "/commits");

        // Todos los términos deben coincidir (nombre + descripción).
        let ambos = filtered_slash_entries("revisar diff", &customs, &[]);
        assert_eq!(ambos.len(), 1);
        assert_eq!(ambos[0].action, SlashAction::Custom("revisar".into()));

        // Los integrados siguen respondiendo a su catálogo.
        let modelo = filtered_slash_entries("modelo", &customs, &[]);
        assert_eq!(modelo.len(), 1);
        assert_eq!(
            modelo[0].action,
            SlashAction::Builtin(PaletteCommand::ChangeModel)
        );
    }

    #[test]
    fn slash_sin_coincidencias_queda_vacio() {
        let customs = vec![custom("revisar", "Revisa el diff actual")];
        assert!(filtered_slash_entries("zzz-inexistente", &customs, &[]).is_empty());
        assert!(filtered_slash_entries("revisar commit", &customs, &[]).is_empty());
    }

    #[test]
    fn slash_personalizado_no_duplica_integrado() {
        // Un comando personalizado con la misma etiqueta que un integrado se omite.
        let customs = vec![custom("Abrir Inspector", "Duplicado del integrado")];
        let entries = filtered_slash_entries("abrir inspector", &customs, &[]);
        assert!(
            entries
                .iter()
                .all(|entry| matches!(entry.action, SlashAction::Builtin(_)))
        );
        assert!(
            entries
                .iter()
                .all(|entry| entry.label != "/Abrir Inspector")
        );
    }

    #[test]
    fn slash_incluye_skills_al_final() {
        let customs = vec![custom("revisar", "Revisa el diff actual")];
        let skills = vec![
            skill(
                "revisar-pr",
                "Revisa pull requests",
                "cuando pidan revisar un PR",
                SkillSource::Project,
            ),
            skill("deploy", "Despliega el proyecto", "", SkillSource::Global),
        ];
        let entries = filtered_slash_entries("", &customs, &skills);
        assert_eq!(
            entries.len(),
            PaletteCommand::ALL.len() + customs.len() + skills.len(),
            "integrados + personalizados + skills"
        );
        let base = PaletteCommand::ALL.len() + customs.len();
        assert_eq!(
            entries[base].action,
            SlashAction::Skill("revisar-pr".into())
        );
        assert_eq!(entries[base].label, "/skill revisar-pr");
        assert_eq!(entries[base].description, "Revisa pull requests");
        assert_eq!(entries[base].hint, "skill · cuando pidan revisar un PR");
        assert_eq!(entries[base].icon, IconName::Sparkles);
        assert_eq!(
            entries[base + 1].action,
            SlashAction::Skill("deploy".into())
        );
        assert_eq!(entries[base + 1].hint, "skill · global");
        // `SlashAction::Skill` se construye y compara por nombre.
        assert_eq!(
            entries[base].action,
            SlashAction::Skill("revisar-pr".to_string())
        );
        assert_ne!(
            entries[base].action,
            SlashAction::Skill("deploy".to_string())
        );
    }

    #[test]
    fn slash_query_skill_muestra_todas_y_filtra_por_terminos() {
        let skills = vec![
            skill(
                "revisar-pr",
                "Revisa pull requests",
                "cuando pidan revisar un PR",
                SkillSource::Project,
            ),
            skill(
                "deploy",
                "Despliega el proyecto",
                "al publicar una versión",
                SkillSource::Global,
            ),
        ];
        // "skill" muestra todas las skills (sin los integrados).
        let solo_skill = filtered_slash_entries("skill", &[], &skills);
        assert_eq!(
            solo_skill.len(),
            skills.len(),
            "solo deben aparecer las skills: {:?}",
            solo_skill.iter().map(|e| &e.label).collect::<Vec<_>>()
        );
        assert!(
            solo_skill
                .iter()
                .all(|entry| matches!(entry.action, SlashAction::Skill(_)))
        );
        // "skills" y "skill list" devuelven solo la entrada SkillList (/skills).
        for query in ["skills", "/SKILLS", "skill list", "/skill list"] {
            let lista = filtered_slash_entries(query, &[], &skills);
            assert_eq!(lista.len(), 1, "query {query:?} debe devolver solo /skills");
            assert_eq!(lista[0].action, SlashAction::SkillList);
            assert_eq!(lista[0].label, "/skills");
            assert_eq!(lista[0].description, "Listar skills disponibles");
            assert_eq!(lista[0].hint, "skills · listar");
            assert_eq!(lista[0].icon, IconName::Sparkles);
        }

        // Por nombre.
        let por_nombre = filtered_slash_entries("deploy", &[], &skills);
        assert_eq!(por_nombre.len(), 1);
        assert_eq!(por_nombre[0].action, SlashAction::Skill("deploy".into()));
        // Prefijo `skill ` y todos los términos en nombre/descripción/cuándo.
        let por_prefijo = filtered_slash_entries("skill revisar pr", &[], &skills);
        assert_eq!(por_prefijo.len(), 1);
        assert_eq!(
            por_prefijo[0].action,
            SlashAction::Skill("revisar-pr".into())
        );
        // Por descripción.
        let por_desc = filtered_slash_entries("pull requests", &[], &skills);
        assert_eq!(por_desc.len(), 1);
        assert_eq!(por_desc[0].label, "/skill revisar-pr");
        // Por when_to_use.
        let por_cuando = filtered_slash_entries("skill versión", &[], &skills);
        assert_eq!(por_cuando.len(), 1);
        assert_eq!(por_cuando[0].action, SlashAction::Skill("deploy".into()));
        // Sin coincidencias.
        assert!(filtered_slash_entries("skill zzz-inexistente", &[], &skills).is_empty());
    }

    #[test]
    fn slash_skills_devuelve_entrada_skill_list() {
        let skills = vec![skill(
            "deploy",
            "Despliega el proyecto",
            "",
            SkillSource::Global,
        )];
        let entries = filtered_slash_entries("skills", &[], &skills);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].action, SlashAction::SkillList);
        assert_eq!(entries[0].label, "/skills");
        assert_eq!(entries[0].description, "Listar skills disponibles");
        assert_eq!(entries[0].hint, "skills · listar");
        assert_eq!(entries[0].icon, IconName::Sparkles);
    }

    #[test]
    fn slash_omite_skills_bloqueantes() {
        let mut rota = skill("rota", "Descripción", "siempre", SkillSource::Project).0;
        rota.problems.push("frontmatter sin cerrar".to_string());
        let mut vacia = skill("vacia", "", "", SkillSource::Project).0;
        vacia
            .problems
            .push("falta `name` en el frontmatter".to_string());
        let skills = vec![
            (rota, String::new()),
            (vacia, String::new()),
            skill("buena", "Válida", "", SkillSource::Global),
        ];
        let entries = filtered_slash_entries("", &[], &skills);
        assert!(
            entries
                .iter()
                .all(|entry| entry.action != SlashAction::Skill("rota".into()))
        );
        assert!(
            entries
                .iter()
                .all(|entry| entry.action != SlashAction::Skill("vacia".into()))
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.action == SlashAction::Skill("buena".into()))
        );
    }
}
