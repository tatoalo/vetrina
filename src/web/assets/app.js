const out = document.getElementById("overview");

fetch("api/overview")
  .then((response) => response.json())
  .then((overview) => {
    out.textContent = JSON.stringify(overview, null, 2);
  })
  .catch((error) => {
    out.textContent = String(error);
  });
