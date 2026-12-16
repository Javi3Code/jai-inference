//! The persistent legend and tooltip copy — all in Spanish (L8).
//!
//! The `/stats` key names stay English because they are a wire contract
//! (S9: no renames); every one of them is explained here in plain Spanish:
//! *qué es* and *qué pasa si lo cambias*. The legend is persistent (always
//! visible) and every technical term in the UI carries a hover/focus tooltip
//! with the same copy — no dark magic, and the truthfulness rules of the
//! design canvas hold: there is no queue to flush, pause floors the limits,
//! `set_enforced(false)` disables enforcement (the opposite of pausing),
//! `priority` is inert.

/// One explained term: the wire key (English, contract) plus the Spanish
/// explanation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Term {
    /// The key shown to the user (English wire contract or plain Spanish
    /// label for concepts that have no single key).
    pub key: &'static str,
    /// Whether the term belongs to the persistent legend (the full list of
    /// technical terms), as opposed to tooltip-only copy.
    pub legend: bool,
    /// Qué es — plain Spanish.
    pub what: &'static str,
    /// Qué pasa si lo cambias (or why it cannot change) — plain Spanish.
    pub if_changed: &'static str,
    /// Optional status chip shown next to the term (e.g. "inerte").
    pub chip: Option<&'static str>,
}

/// The terms every dashboard must explain (L8 requirement 3 + the task's
/// coverage list). The legend test asserts every one of these has an entry.
pub const REQUIRED_TERMS: &[&str] = &[
    "pressure_score",
    "max_concurrent",
    "max_requests_per_minute",
    "shed_total",
    "oldest_wait_ms",
    "parked waiters",
    "tokens.reserved",
    "paused",
    "enforced",
    "avg_ttft_ms",
    "priority",
];

/// The full term table: the 11 persistent legend terms plus the
/// tooltip-only copy for read-only counters. Copy adapted from the 06
/// direction (design/gateway-control-dashboard/06-panel-escalable-es.html).
pub const TERMS: &[Term] = &[
    Term {
        key: "pressure_score",
        legend: true,
        what: "Puntuación de 0 a 1 de qué tan fuerte se empuja el sistema ahora mismo, suavizada en las últimas muestras.",
        if_changed: "no se fija directamente: sigue a la carga. Si se mantiene por encima de 0,75 varias muestras seguidas, el controlador baja los límites al mínimo él solo (pausa en el suelo).",
        chip: None,
    },
    Term {
        key: "max_concurrent",
        legend: true,
        what: "Cuántas peticiones pueden correr a la vez — el número de huecos.",
        if_changed: "súbela: corren más peticiones a la vez, pero el Mac trabaja más y cada una puede ir más lenta. Bájala: corren menos y las que esperan esperan más. Por debajo de los huecos ocupados, las peticiones en marcha terminan, pero no se admite ninguna nueva.",
        chip: None,
    },
    Term {
        key: "max_requests_per_minute",
        legend: true,
        what: "El tope de cuántas peticiones nuevas pueden empezar por minuto (RPM).",
        if_changed: "súbelo: entran más peticiones cada minuto, pero el modelo puede atrasarse y las respuestas empiezan más lentas. Bájalo: el sistema se protege rechazando algunas peticiones (shed_total sube).",
        chip: None,
    },
    Term {
        key: "shed_total",
        legend: true,
        what: "Peticiones rechazadas porque el sistema estaba lleno: se les cerró la puerta.",
        if_changed: "es un contador de solo lectura — no se puede cambiar. Si sube, estás rechazando trabajo: sube la concurrencia o el RPM para dejar entrar más.",
        chip: None,
    },
    Term {
        key: "oldest_wait_ms",
        legend: true,
        what: "Cuánto tiempo (en milisegundos) lleva esperando la petición más antigua un hueco libre.",
        if_changed: "es solo lectura — no se puede cambiar. Un valor alto significa que las peticiones se están acumulando; subir la concurrencia despierta a las que esperan al instante.",
        chip: None,
    },
    Term {
        key: "parked waiters",
        legend: true,
        what: "Peticiones que llegaron cuando todos los huecos estaban llenos y esperan uno libre.",
        if_changed: "no se editan — pero subir la concurrencia las deja entrar directamente. No existe una acción aparte de «vaciar la cola»: no hay cola que vaciar; el desbloqueo es subir el límite.",
        chip: None,
    },
    Term {
        key: "tokens.reserved",
        legend: true,
        what: "Tokens reservados para peticiones que ya están en marcha.",
        if_changed: "es solo lectura aquí. Crece y se encoge con el trabajo en vuelo; el techo es el presupuesto por minuto (tokens.max_tokens_per_minute) — rara vez es la restricción.",
        chip: None,
    },
    Term {
        key: "paused",
        legend: true,
        what: "Las admisiones nuevas se sujetan a un suelo (concurrencia 1 + un RPM mínimo) hasta que baje la presión o reanudes.",
        if_changed: "pausar no es parar: las peticiones en marcha terminan; solo esperan las nuevas. Reanudar levanta el suelo y el control normal continúa.",
        chip: None,
    },
    Term {
        key: "enforced",
        legend: true,
        what: "El interruptor maestro: activado = los límites se aplican a cada petición; desactivado = cada petición pasa sin control.",
        if_changed: "desactivarlo (set_enforced(false)) quita TODA la protección: nada se limita ni se rechaza. Es lo contrario de pausar — una pausa sujeta las admisiones nuevas a un suelo; esto las suelta todas. Solo para emergencias.",
        chip: None,
    },
    Term {
        key: "avg_ttft_ms",
        legend: true,
        what: "Tiempo medio, en milisegundos, desde que se envía una petición hasta que vuelve el primer token (ventana reciente).",
        if_changed: "es solo lectura. Sube cuando el modelo se satura; bajar la concurrencia o el RPM puede devolverlo a la baja.",
        chip: None,
    },
    Term {
        key: "priority",
        legend: true,
        what: "Campo opcional (0–9) que el cliente puede enviar con la petición.",
        if_changed: "hoy no hace nada: pasa de largo sin reordenar ni cambiar la admisión. Está reservado para un planificador futuro; hoy no afecta a nada.",
        chip: Some("inerte"),
    },
    // Tooltip-only copy: read-only counters explained on hover/focus.
    Term {
        key: "in_use",
        legend: false,
        what: "Cuántos huecos de concurrencia están ocupados por peticiones en marcha ahora mismo.",
        if_changed: "es solo lectura. in_use igual a max_concurrent significa que el sistema está saturado: esta es la restricción que manda; subir max_concurrent es el desbloqueo.",
        chip: None,
    },
    Term {
        key: "requests_served",
        legend: false,
        what: "Peticiones completadas con éxito desde que arrancó el proxy.",
        if_changed: "es solo lectura — solo cuenta. No se puede cambiar.",
        chip: None,
    },
    Term {
        key: "errors",
        legend: false,
        what: "Peticiones que fallaron desde que arrancó el proxy.",
        if_changed: "es solo lectura — solo cuenta. Si sube de golpe, mira las respuestas del modelo antes de tocar los límites.",
        chip: None,
    },
    Term {
        key: "requests_rejected_total",
        legend: false,
        what: "Peticiones rechazadas por el límite más las que expiraron esperando (shed_total + timed_out_total).",
        if_changed: "es solo lectura. Sube cuando el sistema rechaza trabajo: es la señal para subir concurrencia o RPM.",
        chip: None,
    },
    Term {
        key: "avg_tok_s",
        legend: false,
        what: "Tokens por segundo medios de la ventana reciente: a qué velocidad responde el modelo.",
        if_changed: "es solo lectura. Cae cuando el modelo va saturado; es contexto para decidir, no un mando.",
        chip: None,
    },
    Term {
        key: "completion_tokens_total",
        legend: false,
        what: "Tokens de respuesta generados en total, acumulados desde que arrancó el proxy.",
        if_changed: "es solo lectura — solo acumula. Útil para ver el ritmo de trabajo real, no para limitarlo.",
        chip: None,
    },
];

/// Look up a term by key.
pub fn term(key: &str) -> Option<&'static Term> {
    TERMS.iter().find(|term| term.key == key)
}

/// The persistent legend: every term with `legend: true`, in table order.
pub fn legend_terms() -> impl Iterator<Item = &'static Term> {
    TERMS.iter().filter(|term| term.legend)
}

/// The Spanish stopword check used by the coverage test: a Spanish
/// explanation contains at least one of these.
pub const SPANISH_MARKERS: &[&str] = &[
    "qué ", "qué.", "se ", "no ", "el ", "la ", "los ", "las ", "un ", "una ", "de ", "que ",
    "es ", "si ", "más ", "solo ", "cada ",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_required_term_has_a_spanish_explanation() {
        for required in REQUIRED_TERMS {
            let entry = term(required)
                .unwrap_or_else(|| panic!("required term {required:?} must have an entry"));
            assert!(
                entry.legend,
                "{required:?} must be in the persistent legend"
            );
            assert!(
                entry.what.chars().count() > 20,
                "{:?}: 'qué es' must be a real explanation, got {:?}",
                required,
                entry.what
            );
            assert!(
                entry.if_changed.chars().count() > 20,
                "{:?}: 'qué pasa si' must be a real explanation, got {:?}",
                required,
                entry.if_changed
            );
            for (field, text) in [("what", entry.what), ("if_changed", entry.if_changed)] {
                assert!(
                    SPANISH_MARKERS.iter().any(|marker| text.contains(marker)),
                    "{:?}.{field} must be Spanish, got: {text}",
                    required
                );
            }
        }
    }

    #[test]
    fn enforced_entry_says_it_is_the_opposite_of_pause() {
        let entry = term("enforced").expect("enforced entry");
        assert!(
            entry.if_changed.contains("contrario de pausar"),
            "the kill switch must be documented as the opposite of pause: {}",
            entry.if_changed
        );
    }

    #[test]
    fn parked_waiters_entry_says_there_is_no_queue_to_flush() {
        let entry = term("parked waiters").expect("parked waiters entry");
        let text = format!("{} {}", entry.what, entry.if_changed);
        assert!(
            text.contains("no hay cola que vaciar") || text.contains("No existe una cola"),
            "must state the no-queue truth: {text}"
        );
    }

    #[test]
    fn priority_entry_is_marked_inert() {
        let entry = term("priority").expect("priority entry");
        assert_eq!(entry.chip, Some("inerte"));
        assert!(entry.what.contains("0–9"), "got: {}", entry.what);
    }

    #[test]
    fn legend_has_the_eleven_persistent_terms() {
        let count = legend_terms().count();
        assert_eq!(
            count, 11,
            "the persistent legend carries 11 terms, got {count}"
        );
    }

    #[test]
    fn every_ui_hint_key_resolves_to_explained_copy() {
        // Every key the UI can hint at must exist with non-empty copy.
        let hint_keys = [
            "pressure_score",
            "max_concurrent",
            "max_requests_per_minute",
            "shed_total",
            "oldest_wait_ms",
            "in_use",
            "tokens.reserved",
            "paused",
            "enforced",
            "avg_ttft_ms",
            "avg_tok_s",
            "requests_served",
            "errors",
            "requests_rejected_total",
            "completion_tokens_total",
            "priority",
        ];
        for key in hint_keys {
            let entry = term(key).unwrap_or_else(|| panic!("hint key {key:?} must resolve"));
            assert!(!entry.what.is_empty(), "{key:?} needs 'qué es'");
            assert!(!entry.if_changed.is_empty(), "{key:?} needs 'qué pasa si'");
        }
    }

    #[test]
    fn no_term_copy_is_english_only() {
        // Belt and braces: every explanation in the table passes the
        // Spanish marker check (the UI copy is Spanish, L8).
        for entry in TERMS {
            for text in [entry.what, entry.if_changed] {
                assert!(
                    SPANISH_MARKERS.iter().any(|marker| text.contains(marker)),
                    "{:?} must be Spanish, got: {text}",
                    entry.key
                );
            }
        }
    }
}
