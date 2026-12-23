use crate::types::{FlashPhase, ResolvedFsMode};

// Each key requires both translations. Keep labels short enough for a 72-column terminal.
macro_rules! messages {
    ($($key:ident: $en:literal, $ru:literal;)*) => {
        pub struct Text { $(pub $key: &'static str,)* }
        pub static EN: Text = Text { $($key: $en,)* };
        pub static RU: Text = Text { $($key: $ru,)* };
    };
}

messages! {
    language: "l  en", "l  ru";
    resize: "resize to at least 72 x 20", "увеличь окно до 72 × 20";
    preview: "view only", "просмотр";
    quit: "q  quit", "q  выход";
    refresh: "r  refresh", "r  обновить";
    usb_only: "a  usb only", "a  только usb";
    all_disks: "a  all disks", "a  все диски";
    options: "p  options", "p  настройки";
    download: "d  catalog", "d  каталог";
    catalog: " microsoft iso catalog ", " каталог iso microsoft ";
    catalog_help: " evaluation editions only  /  x64  /  select an image, then enter",
                  " пробные версии  /  x64  /  выбери образ и нажми enter";
    custom: "paste a microsoft link", "своя ссылка microsoft";
    need_aria: "install aria2 to download images (aria2c)", "для загрузки установи aria2 (aria2c)";
    downloading: "downloading", "загрузка";
    save_here: "save to", "папка";
    review: "review & write", "к записи";
    apply: "enter  apply", "enter  применить";
    cancel: "esc  cancel", "esc  отмена";
    back: "enter  back to setup", "enter  назад";
    drives: " 01  usb drives ", " 01  usb-накопители ";
    disks: " 01  all disks ", " 01  все диски ";
    empty: " no drives found\n plug one in and press r", " дисков нет\n подключи флешку и нажми r";
    system: "system", "системный";
    readonly: "read only", "только чтение";
    path: "path to iso / img", "путь к iso / img";
    image_title: " 02  image ", " 02  образ ";
    browse: "o  browse", "o  открыть";
    files: "files", "файлов";
    suggested: "best fit", "выбор";
    no_iso: " choose an iso or enter its path", " выбери iso или введи путь";
    details: " image details ", " об образе ";
    scheme: " 03  partition table ", " 03  разметка ";
    fs: " file system ", " файловая система ";
    auto: "auto", "авто";
    split: "fat32 + split wim", "fat32 + части wim";
    label: "volume label", "метка тома";
    portable: " 04  portable windows ", " 04  windows на usb ";
    raw_image: " raw image ", " raw образ ";
    raw_mode: "raw (dd)", "raw (dd)";
    extract_mode: "linux extract", "linux extract";
    extract_note: " linux extract\n\n iso files are copied to fat32 or ext4.\n uefi boot files are kept in /efi; legacy bios boot uses syslinux/extlinux or grub.\n\n fat32 keeps a single partition; ext4 creates an esp + ext4 root and preserves symlinks and permissions.",
                  " linux extract\n\n файлы iso копируются на fat32 или ext4.\n файлы uefi остаются в /efi; legacy bios использует syslinux/extlinux или grub.\n\n fat32 — один раздел; ext4 — esp + ext4 и сохраняет симлинки и права.";
    raw_hybrid: "hybrid iso (raw/dd)", "гибридный iso (raw/dd)";
    raw_disk: "raw disk image (dd)", "образ диска (dd)";
    raw_note: " raw/dd write\n\n the image is written byte-for-byte to the whole drive.\n no partitioning, formatting or file copying.\n\n partition table, file system, label and windows setup settings don't apply here.",
              " запись raw/dd\n\n образ пишется побайтово на весь диск.\n без разметки, форматирования и копирования файлов.\n\n разметка, файловая система, метка и настройки установки windows здесь не действуют.";
    extract_switch: "e  switch to linux extract", "e  режим linux extract";
    raw_switch: "e  switch to raw (dd)", "e  режим raw (dd)";
    experimental: "experimental", "эксперимент";
    setup: " 04  windows setup ", " 04  установка windows ";
    hardware: "skip hardware checks", "без проверки железа";
    offline: "allow offline setup", "установка без сети";
    bitlocker: "disable auto bitlocker", "не включать bitlocker";
    privacy: "skip privacy prompts", "без вопросов о приватности";
    admin: " local admin: ", " админ: ";
    unset: "not set", "не задан";
    choose: " open windows iso ", " выбрать iso windows ";
    picker_help: " click or enter to open  /  backspace to go up", " клик или enter — открыть  /  backspace — на уровень выше";
    parent: "up one level", "на уровень выше";
    scan_toggle: "b   check for unreadable blocks before erasing", "b   проверить чтение диска до стирания";
    verify_toggle: "v   verify written files (sha-256)", "v   сверить файлы после записи (sha-256)";
    portable_toggle: "w   windows to go / x64 uefi (experimental)", "w   windows to go / x64 uefi (эксперимент)";
    previous: "-  previous", "-  назад";
    next: "+  next", "+  дальше";
    index: "wim / esd index", "индекс wim / esd";
    write_options: " write options ", " параметры записи ";
    options_help: " scan reads the whole drive and stops at the first read error.\n verification compares files after remounting the drive.\n\n windows to go installs windows on usb, not the installer.\n needs a 32 gb or larger drive, wimlib and bcd-sys.\n installer settings don't apply here.",
                  " проверка чтения остановится на первой ошибке диска.\n после записи файлы сверяются при повторном подключении.\n\n windows to go ставит на usb саму систему, а не установщик.\n нужен диск от 32 гб, wimlib и bcd-sys.\n настройки установщика в этом режиме не действуют.";
    download_help: " download windows from microsoft\n\n 1. open https://www.microsoft.com/software-download/windows11\n 2. choose the edition and language. copy the direct iso link.\n 3. paste it here. the file goes in the current folder.",
                   " скачать windows с сайта microsoft\n\n 1. открой https://www.microsoft.com/software-download/windows11\n 2. выбери выпуск и язык. скопируй прямую ссылку на iso.\n 3. вставь её сюда. файл сохранится в текущей папке.";
    url: " https link / del to clear ", " ссылка https / del — очистить ";
    start_download: "enter  download", "enter  скачать";
    downloaded: "downloaded", "скачано";
    bad_link: "use a direct https link to an iso on microsoft's site", "нужна прямая https-ссылка на iso с сайта microsoft";
    failed_download: "download failed. check the link and free space", "не удалось скачать iso. проверь ссылку и место на диске";
    confirm: " confirm erase ", " подтверждение ";
    warning: " all data on this drive will be erased", " все данные на этом диске будут стёрты";
    erase: "y  erase and write", "y  стереть и записать";
    target: "drive", "диск";
    mode: "mode", "режим";
    installer: "windows installer", "установщик windows";
    scan: "scan", "чтение";
    verify: "verify", "сверка";
    yes: "yes", "да";
    no: "no", "нет";
    arch: "architecture", "архитектура";
    table: "partition table", "разметка";
    supported: "supported", "поддерживается";
    disable: "turn off for uefi:ntfs", "отключи для uefi:ntfs";
    depends: "depends on the bootloader", "зависит от загрузчика";
    select: "choose a drive and an image", "выбери диск и образ";
    scan_error: "can't list drives", "не удалось прочитать список дисков";
    no_drive: "choose a drive first. press r to refresh", "сначала выбери диск. r — обновить список";
    protected: "protected system drive", "системный диск защищён";
    missing: "iso not found", "образ не найден";
    root: "to write, run sudo dildows-deployer", "для записи запусти sudo dildows-deployer";
    cannot_write: "can't start", "запись невозможна";
    cancelled: "write cancelled", "запись отменена";
    keep: " keep the drive connected until writing finishes", " не отключай диск до конца записи";
    done: "done. you can remove the drive", "готово. диск можно отключить";
    error: "error", "ошибка";
    pending: "pending", "в кэше";
    status: " status ", " состояние ";
    progress: " progress ", " ход записи ";
    log: " log ", " журнал ";
    preflight: "checking iso and drive", "проверяем образ и диск";
    block_scan: "reading the drive", "проверяем чтение диска";
    applying: "installing windows to go", "ставим windows to go";
    verifying: "verifying files", "сверяем файлы";
    unmount: "unmounting partitions", "отключаем разделы";
    partition: "creating partitions", "создаём разделы";
    format: "formatting", "форматируем диск";
    boot: "writing uefi:ntfs", "записываем uefi:ntfs";
    mount: "opening iso", "открываем образ";
    copy: "copying files", "копируем файлы";
    splitting: "splitting install.wim", "делим install.wim на части";
    post: "setting up boot files", "готовим загрузчик";
    writing_image: "writing raw image", "записываем образ";
    bootloader: "installing bootloader", "устанавливаем загрузчик";
    sync: "flushing writes", "завершаем запись";
    no_split: "install wimtools for fat32", "для fat32 нужен wimtools";
    no_efi: "no efi bootloader in iso", "в образе нет загрузчика efi";
    arm: "use gpt for arm64", "для arm64 лучше gpt";
}

pub fn detect() -> &'static Text {
    let locale = ["DILDOWS_LANG", "LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    from_locale(&locale)
}

fn from_locale(value: &str) -> &'static Text {
    match value.split(['_', '-', '.', '@']).next() {
        Some(code) if code.eq_ignore_ascii_case("ru") => &RU,
        _ => &EN,
    }
}

impl Text {
    pub fn toggle(&self) -> &'static Self {
        if std::ptr::eq(self, &RU) { &EN } else { &RU }
    }

    pub fn flag(&self, value: bool) -> &'static str {
        if value { self.yes } else { self.no }
    }

    pub fn filesystem(&self, value: ResolvedFsMode) -> &'static str {
        match value {
            ResolvedFsMode::Fat32 => "fat32",
            ResolvedFsMode::Fat32WimSplit => self.split,
            ResolvedFsMode::NtfsUefiNtfs => "ntfs + uefi:ntfs",
            ResolvedFsMode::WindowsToGo => "ntfs + efi",
        }
    }

    pub fn phase(&self, phase: FlashPhase) -> &'static str {
        match phase {
            FlashPhase::Preflight => self.preflight,
            FlashPhase::Scan => self.block_scan,
            FlashPhase::Apply => self.applying,
            FlashPhase::Verify => self.verifying,
            FlashPhase::Unmount => self.unmount,
            FlashPhase::Partition => self.partition,
            FlashPhase::Format => self.format,
            FlashPhase::WriteUefiNtfs => self.boot,
            FlashPhase::MountIso => self.mount,
            FlashPhase::CopyFiles => self.copy,
            FlashPhase::SplitWim => self.splitting,
            FlashPhase::PostProcess => self.post,
            FlashPhase::InstallBootloader => self.bootloader,
            FlashPhase::WriteRaw => self.writing_image,
            FlashPhase::SyncBuffers => self.sync,
            FlashPhase::Done => self.done,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_codes_and_fallback() {
        for name in ["ru_RU.UTF-8", "ru", "RU-ru"] {
            assert_eq!(from_locale(name).cancel, "esc  отмена");
        }
        for name in ["C", "en_US.UTF-8", "fr_FR", "rust"] {
            assert_eq!(from_locale(name).cancel, "esc  cancel");
        }
    }
}
