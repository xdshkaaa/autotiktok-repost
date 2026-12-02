import RFB from '/novnc/core/rfb.js';

const token = location.hash.slice(1);
const status = document.getElementById('status');
const screen = document.getElementById('screen');

if (/^[A-Za-z0-9_-]{43}$/.test(token)) {
  history.replaceState(null, '', '/');
  status.textContent = 'Подключаемся к браузеру на VPS…';
  screen.hidden = false;
  const connection = new WebSocket(`wss://${location.host}/socket`, ['autotiktok-vnc', token]);
  const viewer = new RFB(screen, connection);
  viewer.scaleViewport = true;
  viewer.addEventListener('connect', () => {
    status.textContent = 'Войди или пройди проверку в окне TikTok. Результат придёт в Telegram.';
  });
  viewer.addEventListener('disconnect', () => {
    screen.hidden = true;
    status.textContent = 'Соединение закрыто. Дождись сообщения бота в Telegram.';
  });
}
