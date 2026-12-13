//! English source strings, Italian translations (as plusone/i18n.py: the
//! app is small enough that a table beats a gettext toolchain). Italian
//! when Windows' language is.

use std::sync::OnceLock;

fn italian() -> bool {
    static IT: OnceLock<bool> = OnceLock::new();
    *IT.get_or_init(|| {
        if let Ok(lang) = std::env::var("PLUSONE_LANG") {
            return lang.starts_with("it");
        }
        let mut name = [0u16; 85];
        let n = unsafe { windows::Win32::Globalization::GetUserDefaultLocaleName(&mut name) };
        n > 0 && String::from_utf16_lossy(&name[..n as usize]).to_lowercase().starts_with("it")
    })
}

pub fn tr(text: &'static str) -> &'static str {
    if !italian() {
        return text;
    }
    match text {
        "Second screen" => "Secondo schermo",
        "For the PC" => "Per il PC",
        "Camera" => "Fotocamera",
        "Microphone" => "Microfono",
        "Front" => "Frontale",
        "Back" => "Posteriore",
        "The tablet's camera as this PC's webcam, in every program. It is installed once; Windows asks for permission." =>
            "La fotocamera del tablet come webcam del PC, in tutti i programmi. Si installa una volta; Windows chiede il permesso.",
        "Installing…" => "Installazione…",
        "Install the webcam" => "Installa la webcam",
        "The tablet's camera as a webcam" => "La fotocamera del tablet come webcam",
        "Ready: it turns on when a program uses it" => "Pronta: si accende quando un programma la usa",
        "A program uses it: reaching the tablet…" => "Un programma la usa: collegamento al tablet…",
        "The tablet's camera goes to the program" => "La fotocamera del tablet va al programma",
        "The camera is off on the tablet: turn it on in Plus One there, under For the PC." =>
            "Sul tablet la fotocamera è spenta: accendila in Plus One, sotto Per il PC.",
        "In Teams, Zoom or the browser, choose the webcam “Plus One (tablet)”." =>
            "In Teams, Zoom o nel browser scegli la webcam “Plus One (tablet)”.",
        "Speakers" => "Casse",
        "Tablet speakers" => "Casse del tablet",
        "The PC's sound on the tablet" => "Il suono del PC sul tablet",
        "The PC's sound goes to the tablet" => "Il suono del PC va al tablet",
        "Waiting for the tablet…" => "In attesa del tablet…",
        "The speakers are off on the tablet: turn them on in Plus One there, under For the PC." =>
            "Sul tablet le casse sono spente: accendile in Plus One, sotto Per il PC.",
        "The tablet said no ({reason})" => "Il tablet ha detto no ({reason})",
        "The PC still plays on its own speakers too: mute it to hear the sound on the tablet alone. The PC's volume sets the tablet's." =>
            "Il PC suona anche dalle sue casse: silenzialo per sentire il suono solo sul tablet. Il volume del PC regola quello del tablet.",
        "Camera and microphone" => "Fotocamera e microfono",
        "Coming soon on Windows." => "Presto anche su Windows.",
        "Tablets" => "Tablet",
        "General" => "Generale",
        "Use as second screen" => "Usa come secondo schermo",
        "Disconnect" => "Scollega",
        "Cancel" => "Annulla",
        "Ready" => "Pronto",
        "Connecting…" => "Collegamento…",
        "Connected" => "Connesso",
        "Problem" => "Problema",
        "No tablet" => "Nessun tablet",
        "Install Plus One on the tablet too, then pair it to use it as a second screen, a webcam and more." =>
            "Installa Plus One anche sul tablet, poi abbinalo per usarlo come secondo schermo, webcam e altro.",
        "Pair a tablet" => "Abbina un tablet",
        "Pair another tablet…" => "Abbina un altro tablet…",
        "Get the tablet app" => "Scarica l'app per il tablet",
        "Picture" => "Immagine",
        "Screen shown" => "Schermo mostrato",
        "Automatic" => "Automatico",
        "primary" => "principale",
        "Quality" => "Qualità",
        "Balanced" => "Equilibrata",
        "Sharper text" => "Testo più nitido",
        "For weak Wi-Fi" => "Per Wi-Fi debole",
        "Sharper text takes more of the Wi-Fi" => "Il testo più nitido usa più Wi-Fi",
        "Frames a second" => "Fotogrammi al secondo",
        "Touch and pen" => "Touch e penna",
        "Touch and S Pen" => "Touch e S Pen",
        "Fingers and the pen drive the desktop; the pen with pressure and tilt" =>
            "Dita e penna comandano il desktop; la penna con pressione e inclinazione",
        "An extended display needs a virtual monitor: install a virtual display driver (see the README). Until then the main screen is shown." =>
            "Per uno schermo esteso serve un monitor virtuale: installa un driver di schermo virtuale (vedi il README). Fino ad allora viene mostrato lo schermo principale.",
        "The one in use gets the desktop." => "Quello in uso riceve il desktop.",
        "In use" => "In uso",
        "Use" => "Usa",
        "Forget" => "Dimentica",
        "Tablet address (optional)" => "Indirizzo del tablet (facoltativo)",
        "Only where the network hides the tablet: its IP, as the tablet shows it." =>
            "Solo se la rete nasconde il tablet: il suo IP, come lo mostra il tablet.",
        "Pairing" => "Abbinamento",
        "On the tablet, open Plus One and tap “Pair a new PC”." =>
            "Sul tablet apri Plus One e tocca “Abbina un nuovo PC”.",
        "Tablets nearby" => "Tablet nelle vicinanze",
        "Looking on the network…" => "Ricerca sulla rete…",
        "Or its address" => "Oppure il suo indirizzo",
        "Pair" => "Abbina",
        "Close" => "Chiudi",
        "Does the tablet show this code?" => "Il tablet mostra questo codice?",
        "It matches" => "Corrisponde",
        "It does not" => "Non corrisponde",
        "Paired with {name}" => "Abbinato con {name}",
        "Ready in the background" => "Pronto in background",
        "Starts at sign-in, in the notification area" => "Si avvia all'accesso, nell'area di notifica",
        "Closing the window keeps Plus One in the notification area; Exit there ends it." =>
            "Chiudendo la finestra Plus One resta nell'area di notifica; da lì Esci lo chiude.",
        "Open Plus One" => "Apri Plus One",
        "Exit" => "Esci",
        "Encoder" => "Encoder",
        "About Plus One" => "Informazioni su Plus One",
        "The tablet's screen, pen and touch for this PC." => "Schermo, penna e touch del tablet per questo PC.",
        other => other,
    }
}
