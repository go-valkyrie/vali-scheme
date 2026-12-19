;;; requirement: reverse never changes a list the program can still reach
;;; found-in: precise counting reverses a list in place when only its argument refers to it
;;; kind: scheme

(import (scheme base) (srfi 64))

(define (build n)
  (let loop ((i n) (acc '()))
    (if (= i 0) acc (loop (- i 1) (cons i acc)))))

(define (rev-map f xs)
  (let loop ((xs xs) (acc '()))
    (if (null? xs) (reverse acc) (loop (cdr xs) (cons (f (car xs)) acc)))))

(define (message thunk)
  (guard (e ((error-object? e) (error-object-message e))) (thunk)))

(test-begin "reverse-keeps-shared-lists")

;; Lists nothing else refers to.
(test-equal '() (reverse (build 0)))
(test-equal '(1) (reverse (build 1)))
(test-equal '(2 1) (reverse (build 2)))
(test-equal '(5 4 3 2 1) (reverse (build 5)))
(test-equal (build 100) (reverse (reverse (build 100))))

;; The whole list is still in use.
(let* ((l (build 4)) (r (reverse l)))
  (test-equal '(1 2 3 4) l)
  (test-equal '(4 3 2 1) r))

;; Only the tail is.
(let* ((tail (build 3)) (r (reverse (cons 'a (cons 'b tail)))))
  (test-equal '(1 2 3) tail)
  (test-equal '(3 2 1 b a) r)
  (set-car! r 'x)
  (test-equal '(1 2 3) tail))

;; The tail is a constant, and the result is not.
(let ((r (reverse (cons 1 (cons 2 '(3 4))))))
  (test-equal '(4 3 2 1) r)
  (for-each (lambda (x) (set-car! r x) (set! r (cdr r))) '(a b c d))
  (test-equal '() r))
(test-equal '(4 3 2 1) (reverse '(1 2 3 4)))

;; The result shares no pair with the elements.
(let* ((x (list 1 2)) (r (reverse (list x x))))
  (test-equal '((1 2) (1 2)) r)
  (test-assert (eq? x (car r))))

;; A list held by its own element.
(let ((l (list 1 2 3)))
  (set-car! l l)
  (let ((r (reverse l)))
    (test-equal 3 (car r))
    (test-assert (eq? l (car (cddr r))))
    (test-equal 2 (cadr l))))

;; Re-entering a continuation captured while the list was being built
;; leaves the lists already returned as they were.
(let ((k #f) (results '()) (times 0))
  (let ((r (rev-map (lambda (x)
                      (call/cc (lambda (c) (when (= x 3) (set! k c)) x)))
                    (list 1 2 3 4 5))))
    (set! results (cons r results))
    (set! times (+ times 1))
    (when (< times 3) (k (* times 100))))
  (test-equal '((1 2 200 4 5) (1 2 100 4 5) (1 2 3 4 5)) results))

;; Lists that are not proper.
(define kept (cons 2 3))
(test-assert (string? (message (lambda () (reverse (cons 1 (cons 2 3)))))))
(test-assert (string? (message (lambda () (reverse (cons 1 kept))))))
(test-equal '(2 . 3) kept)
(test-assert
  (string? (message
    (lambda ()
      (let ((l (list 1 2 3)))
        (set-cdr! (cddr l) (cdr l))
        (reverse (cons 0 l)))))))

;; Many, so that epochs and cycle collections run over the results.
(test-equal 5050000
  (let loop ((i 0) (sum 0))
    (if (= i 1000)
        sum
        (loop (+ i 1) (+ sum (apply + (reverse (build 100))))))))

(test-end)
